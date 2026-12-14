//! Context menus and deferred shell actions, always outside the App borrow.

use std::{env, sync::atomic::Ordering, thread};

use anyhow::Result;
use navalia_core::{layout::Rect, magnify::magnify};
use navalia_shell::{end_task::PreparedEndTask, jumplist, launcher, pins, tracker};
use windows::Win32::Foundation::{HWND, POINT};

use crate::{
    folder_menu,
    menu::{self, MenuIcon, MenuItem},
    shell_work::{self, Action as ShellAction},
    strings::{self, text},
};

use super::{
    App, CMD_CLOSE_WINDOW, CMD_EMPTY_BIN, CMD_END_TASK, CMD_FORGET_RECENT, CMD_HIDE_FIXED,
    CMD_JUMP, CMD_OPEN, CMD_QUIT_APP, CMD_QUIT_DOCK, CMD_REMOVE_FOLDER, CMD_REVEAL,
    CMD_RUN_AS_ADMIN, CMD_SETTINGS, CMD_SHORTCUT, CMD_SHOW_DESKTOP, CMD_TASK_MANAGER,
    CMD_TASKBAR_SETTINGS, CMD_TOGGLE_HIDING, CMD_TOGGLE_PIN, CMD_UNGROUP, CMD_WINDOW, MAIN_WINDOW,
    MENU_TITLE_CHARS, MENU_WINDOWS, MenuRequest, MenuTarget, Outside, Role, Stage,
    events::menu_bar_refresh,
    lifecycle::{main_window, request_quit},
    preferences::{
        explorer_id, fixed_item_preference, forget_shortcuts_folder, hide_fixed_item, save_settings,
    },
    shorten, tray_menus, window_of, with_app, with_app_then,
};

/// Pixels of a shortcut's icon in the dock menu: twice the menu's 16, for
/// high-DPI screens.
// Menu symbols from Segoe Fluent Icons, at the same code points in Segoe
// MDL2 Assets on Windows 10.
const GLYPH_OPEN: char = '\u{E8A7}';
const GLYPH_NEW_WINDOW: char = '\u{E78B}';
const GLYPH_PIN: char = '\u{E718}';
const GLYPH_UNPIN: char = '\u{E77A}';
const GLYPH_REMOVE: char = '\u{E738}';
const GLYPH_ADMIN: char = '\u{E7EF}';
const GLYPH_REVEAL: char = '\u{E838}';
const GLYPH_QUIT: char = '\u{E711}';
const GLYPH_END_TASK: char = '\u{E71A}';
const GLYPH_UNGROUP: char = '\u{E71D}';
const GLYPH_CLOSE: char = '\u{E8BB}';
const GLYPH_CHANGE_FOLDER: char = '\u{E8DA}';
const GLYPH_EMPTY_BIN: char = '\u{E74D}';
const GLYPH_SETTINGS: char = '\u{E713}';
const GLYPH_QUIT_DOCK: char = '\u{E7E8}';
const GLYPH_APP_MENU: char = '\u{E8FD}';
const GLYPH_VOLUME: char = '\u{E767}';
const GLYPH_HIDE: char = '\u{ED1A}';

const SHORTCUT_ICON: u32 = 32;

/// A left click on Navalia's tray icon.
pub fn open_settings() {
    run_outside(Outside::OpenSettings);
}

/// A right click on Navalia's tray icon: Settings and Quit.
pub fn show_navalia_menu(anchor: POINT, placement: menu::Placement) {
    with_app_then("tray icon menu", move |app| {
        let dark = if placement == menu::Placement::Below {
            !crate::appearance::menu_bar_light()
        } else {
            !crate::appearance::light()
        };
        Ok(Some(Outside::NavaliaMenu {
            gfx: app.gfx.clone(),
            anchor,
            placement,
            dark,
        }))
    });
}

pub(super) fn run_outside(outside: Outside) {
    let submit = |action| {
        let result = shell_work::dispatch(action);
        if let Err(error) = result {
            navalia_shell::log::line(&format!("operation not started: {error:#}"));
            shell_work::notify_not_started();
        }
    };
    match outside {
        Outside::WindowPreviews {
            gfx,
            app_id,
            windows,
            icon,
            anchor,
            placement,
        } => {
            with_app("open window previews", |app| {
                app.menu_open = true;
                app.render()
            });
            let items: Vec<_> = windows
                .iter()
                .enumerate()
                .map(|(index, hwnd)| {
                    let title = navalia_shell::tracker::title(*hwnd);
                    let label = if title.is_empty() {
                        format!("#{}", index + 1)
                    } else {
                        title.replace('&', "&&")
                    };
                    MenuItem::action(index as u32 + 1, label)
                })
                .collect();
            let chosen = menu::show_previews(
                &gfx,
                main_window(),
                &items,
                &windows,
                icon,
                anchor,
                placement,
                !crate::appearance::light(),
            );
            with_app_then("select window preview", move |app| {
                app.after_menu()?;
                let hwnd = chosen
                    .and_then(|cmd| cmd.checked_sub(1))
                    .and_then(|i| windows.get(i as usize));
                Ok(hwnd
                    .filter(|hwnd| app.windows_of(&app_id).contains(hwnd))
                    .and_then(|hwnd| app.activating(vec![*hwnd])))
            });
        }
        Outside::Open(id) => {
            // Grant foreground activation rights on the UI thread immediately
            // on click so the launched app comes straight to the front.
            // SAFETY: Process-wide Win32 flag; failure is harmless.
            unsafe {
                let _ = windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(
                    windows::Win32::UI::WindowsAndMessaging::ASFW_ANY,
                );
            }
            submit(ShellAction::Open { id });
        }
        Outside::MenuBar(launch) => {
            let _ = std::thread::Builder::new()
                .name("navalia-menubar-launch".into())
                .spawn(move || match launch {
                    super::MenuBarLaunch::QuickSettings => launcher::open_quick_settings(),
                    super::MenuBarLaunch::Notifications => launcher::open_notifications(),
                    super::MenuBarLaunch::Clock { target } => match target {
                        // A target that no longer opens (an uninstalled app) falls
                        // back to what the clock always opened.
                        Some(target) if launcher::open(&target).is_ok() => {}
                        _ => launcher::open_notifications(),
                    },
                    super::MenuBarLaunch::Power => launcher::open_power_settings(),
                    super::MenuBarLaunch::Network => launcher::open_network_list(),
                    super::MenuBarLaunch::Search => launcher::open_search(),
                    super::MenuBarLaunch::TaskView => launcher::open_task_view(),
                    super::MenuBarLaunch::Bluetooth => launcher::open_bluetooth(),
                });
        }
        Outside::OpenStart => launcher::open_start_menu(),
        Outside::Activate(windows) => launcher::activate(&windows),
        Outside::Minimize(windows) => launcher::minimize(&windows),
        Outside::Reveal(path) => submit(ShellAction::Reveal { path }),
        Outside::OpenWith(app, files) => submit(ShellAction::OpenWith { app, files }),
        Outside::Recycle(files) => submit(ShellAction::Recycle { files }),
        Outside::Transfer {
            folder,
            files: paths,
            copy,
        } => submit(ShellAction::Transfer {
            files: paths,
            folder,
            copy,
        }),
        Outside::EmptyBin => submit(ShellAction::EmptyBin),
        Outside::QuitDock => request_quit(),
        Outside::NavaliaMenu {
            gfx,
            anchor,
            placement,
            dark,
        } => {
            const SETTINGS: u32 = 1;
            const QUIT: u32 = 2;
            let t = strings::text();
            let items = [
                MenuItem::action_with_glyph(SETTINGS, t.settings, GLYPH_SETTINGS),
                MenuItem::Separator,
                MenuItem::action_with_glyph(QUIT, t.quit_dock, GLYPH_QUIT_DOCK),
            ];
            with_app("open tray icon menu", |app| {
                app.menu_open = true;
                Ok(())
            });
            let chosen = menu::show(&gfx, main_window(), &items, anchor, dark, placement);
            with_app("close tray icon menu", App::after_menu);
            match chosen {
                Some(SETTINGS) => run_outside(Outside::OpenSettings),
                // The usual exit path, which gives the Windows taskbar back.
                Some(QUIT) => request_quit(),
                _ => {}
            }
        }
        Outside::OpenAsAdmin(id) => submit(ShellAction::OpenAsAdmin { id }),
        Outside::ShowDesktop => launcher::show_desktop(),
        Outside::UnpinFromTaskbar(id) => submit(ShellAction::Unpin { id }),
        Outside::OpenJump { target, program } => submit(ShellAction::OpenJump { target, program }),
        Outside::OpenSettings => {
            // The settings app is installed next to the dock.
            let settings = env::current_exe()
                .ok()
                .map(|exe| exe.with_file_name("navalia-settings.exe"));
            match settings {
                Some(path) if path.exists() => submit(ShellAction::Open {
                    id: path.to_string_lossy().into_owned(),
                }),
                _ => navalia_shell::log::line("navalia-settings.exe not found next to the dock"),
            }
        }
        Outside::TrayOverflow {
            icons,
            known,
            anchor,
        } => tray_menus::list_icons(icons, known, anchor),
        Outside::TrayReady { gfx, ready } => ready.show(&gfx),
        Outside::InputMenu { gfx, anchor, dark } => {
            use navalia_shell::keyboard;
            let context = keyboard::Context::current();
            let layouts = keyboard::layouts(strings::text().keyboard);
            const SETTINGS: u32 = u32::MAX;
            let mut items: Vec<MenuItem> = layouts
                .iter()
                .enumerate()
                .map(|(index, layout)| MenuItem::Action {
                    command: index as u32 + 1,
                    label: layout.name.replace('&', "&&"),
                    checked: context.is_some_and(|context| context.layout == layout.handle),
                    enabled: context.is_some(),
                    icon: None,
                })
                .collect();
            if !items.is_empty() {
                items.push(MenuItem::Separator);
            }
            items.push(MenuItem::action(
                SETTINGS,
                strings::text().keyboard_settings,
            ));
            let owner = main_window();
            with_app("open keyboard switcher", |app| {
                app.menu_open = true;
                Ok(())
            });
            let chosen = menu::show(&gfx, owner, &items, anchor, dark, menu::Placement::Above);
            with_app("close keyboard switcher", App::after_menu);
            if chosen == Some(SETTINGS) {
                submit(ShellAction::Open {
                    id: "ms-settings:regionlanguage".into(),
                });
            } else if let (Some(context), Some(layout)) = (
                context,
                chosen
                    .and_then(|command| command.checked_sub(1))
                    .and_then(|index| layouts.get(index as usize)),
            ) {
                if let Err(error) = context.request(layout.handle) {
                    navalia_shell::log::line(&format!("cambiar teclado: {error}"));
                    shell_work::notify_not_started();
                } else {
                    with_app("input language recheck", |app| {
                        if let Some(bar) = &mut app.menubar {
                            bar.schedule_input_recheck();
                        }
                        Ok(())
                    });
                }
            }
            menu_bar_refresh();
        }
        Outside::MenuBarItemMenu {
            gfx,
            menu,
            manage_icon,
            dark,
        } => {
            let open_app_menu = || {
                menu.tray.as_ref().is_some_and(|icon| {
                    tray_menus::click_tray_icon(
                        icon,
                        navalia_shell::tray::TrayClick::Right,
                        menu.pointer,
                        menu.anchor,
                        None,
                    )
                })
            };
            if !manage_icon && open_app_menu() {
                return;
            }
            const APP_MENU: u32 = 1;
            const HIDE: u32 = 2;
            const SETTINGS: u32 = 3;
            const VOLUME_MIXER: u32 = 4;
            let t = strings::text();
            let mut items = Vec::new();
            if menu.tray.is_some() {
                items.push(MenuItem::action_with_glyph(
                    APP_MENU,
                    t.app_menu,
                    GLYPH_APP_MENU,
                ));
            }
            if menu.key == "volume" {
                items.push(MenuItem::action_with_glyph(
                    VOLUME_MIXER,
                    t.volume_mixer,
                    GLYPH_VOLUME,
                ));
            }
            let shelf_item = menu
                .key
                .strip_prefix(crate::menubar::SHELF_KEY_PREFIX)
                .map(str::to_owned);
            items.push(if shelf_item.is_some() {
                MenuItem::action_with_glyph(HIDE, t.remove_from_shelf, GLYPH_REMOVE)
            } else {
                MenuItem::action_with_glyph(HIDE, t.hide_from_menu_bar, GLYPH_HIDE)
            });
            items.push(MenuItem::Separator);
            items.push(MenuItem::action_with_glyph(
                SETTINGS,
                t.settings,
                GLYPH_SETTINGS,
            ));
            let owner = main_window();
            with_app("open menu bar icon menu", |app| {
                app.menu_open = true;
                Ok(())
            });
            let chosen = menu::show(
                &gfx,
                owner,
                &items,
                menu.anchor,
                dark,
                menu::Placement::Above,
            );
            with_app("close menu bar icon menu", App::after_menu);
            match chosen {
                Some(VOLUME_MIXER) => launcher::open_volume_mixer(menu.anchor.y),
                Some(APP_MENU) => {
                    open_app_menu();
                }
                Some(HIDE) => match shelf_item {
                    Some(item) => {
                        with_app("remove shelf item", move |app| app.remove_shelf_item(&item))
                    }
                    None => with_app("hide menu bar icon", move |app| {
                        app.hide_menu_bar_item(&menu.key)
                    }),
                },
                Some(SETTINGS) => run_outside(Outside::OpenSettings),
                _ => {}
            }
            menu_bar_refresh();
        }
        Outside::EndTask(target) => {
            // Captured kernel handles are Send; no HWND or PID is resolved
            // again after the menu. Never wait on an unresponsive UI thread.
            let started = thread::Builder::new()
                .name("navalia-end-task".into())
                .spawn(move || {
                    if let Err(error) = target.terminate() {
                        navalia_shell::log::line(&format!("end task: {error}"));
                        shell_work::notify_end_task_failed();
                    }
                });
            if started.is_err() {
                shell_work::notify_end_task_failed();
            }
        }
        Outside::Menu(request) => {
            let owner = HWND(MAIN_WINDOW.load(Ordering::Relaxed) as *mut _);
            with_app("open menu", |app| {
                app.menu_open = true;
                app.render()
            });
            let chosen = menu::show(
                &request.gfx,
                owner,
                &request.items,
                request.anchor,
                request.dark,
                request.placement,
            );
            with_app("menu closed", App::after_menu);
            if let Some(command) = chosen {
                with_app_then("menu command", move |app| {
                    app.on_command(request.target, command)
                });
            }
        }
        Outside::FolderMenu {
            folder,
            anchor,
            placement,
            dark,
        } => {
            with_app("open shortcuts folder", |app| {
                app.menu_open = true;
                app.render()
            });
            let chosen = folder_menu::show(main_window(), &folder, anchor, dark, placement);
            with_app("menu closed", App::after_menu);
            if let Some(path) = chosen {
                submit(ShellAction::Open { id: path });
            }
        }
    }
}

impl App {
    pub(super) fn window_previews(&mut self, id: &str) -> Option<Outside> {
        let index = self.hovered?;
        if self.menu_open
            || !self.hovering
            || self.press.is_some()
            || self.drag.is_some()
            || self.entries.get(index)?.id.as_deref() != Some(id)
        {
            return None;
        }
        let windows = self.windows_of(id);
        if windows.len() < 2 {
            return None;
        }
        let anchor = self.anchor_beside(index)?;
        let stage = self.stage.as_ref()?;
        let placement = stage.menu_placement();
        let icon = stage.screen_rect(
            *magnify(
                &stage.layout,
                self.cursor,
                self.amount.value,
                &stage.magnifier,
            )
            .rects
            .get(index)?,
        );
        // Once shown, not again until the pointer leaves the icon: Escape or
        // a click elsewhere must not bring them back a second later.
        self.preview_for = Some(id.to_owned());
        // SAFETY: The input window owns this one-shot hover timer.
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::KillTimer(
                Some(self.input),
                super::WINDOW_PREVIEW_TIMER,
            );
        }
        self.menu_open = true;
        Some(Outside::WindowPreviews {
            gfx: self.gfx.clone(),
            app_id: id.to_owned(),
            windows,
            icon,
            anchor,
            placement,
        })
    }

    /// The shortcuts folder's menu, above its icon. The label hides while
    /// the menu is open, as for the context menu.
    pub(super) fn folder_menu(&mut self, folder: String) -> Result<Option<Outside>> {
        let Some(anchor) = self.hovered.and_then(|index| self.anchor_beside(index)) else {
            return Ok(None);
        };
        let placement = self
            .stage
            .as_ref()
            .map_or(menu::Placement::Above, Stage::menu_placement);
        self.close_group_view();
        self.hovered = None;
        self.hovering = false;
        self.render()?;
        Ok(Some(Outside::FolderMenu {
            folder,
            anchor,
            placement,
            dark: !crate::appearance::light(),
        }))
    }

    /// Where a menu for the icon at `index` opens: just off it, on the side
    /// away from the screen edge (see `Stage::menu_placement`).
    pub(super) fn anchor_beside(&self, index: usize) -> Option<POINT> {
        let stage = self.stage.as_ref()?;
        let state = magnify(
            &stage.layout,
            self.cursor,
            self.amount.value,
            &stage.magnifier,
        );
        let rect = state.rects.get(index)?;
        let gap = (stage.gap / 2.0).round() as i32;
        Some(stage.beside(*rect, gap))
    }

    /// Middle click on an app opens another window of it, as on the Windows
    /// taskbar.
    pub(super) fn on_middle_click(&mut self) -> Result<Option<Outside>> {
        self.close_group_view();
        if self.pointer_at_click()?.is_none() {
            return Ok(None);
        }
        let Some(entry) = self.hovered.and_then(|index| self.entries.get(index)) else {
            return Ok(None);
        };
        if entry.role == Role::Window {
            if let Some(id) = &entry.id
                && let Some(hwnd) = window_of(id)
            {
                navalia_shell::tracker::request_close_window(hwnd);
            }
            return Ok(None);
        }
        let (Some(id), Role::App) = (entry.id.clone(), entry.role) else {
            return Ok(None);
        };
        self.start_bounce(id.clone(), None);
        Ok(Some(Outside::Open(id)))
    }

    pub(super) fn dock_context_menu(
        &self,
        anchor: POINT,
        placement: menu::Placement,
        dark: bool,
    ) -> Outside {
        // Symbols from Segoe Fluent Icons, which Segoe MDL2 Assets on
        // Windows 10 shares at the same code points.
        let (hiding, hiding_glyph) = if self.config.hides_automatically() {
            (text().turn_hiding_off, '\u{E7B3}') // An open eye.
        } else {
            (text().turn_hiding_on, '\u{ED1A}') // A crossed-out eye.
        };
        let mut items: Vec<MenuItem> = self
            .config
            .menu_shortcuts
            .iter()
            .zip(CMD_SHORTCUT..CMD_JUMP)
            .map(|(path, command)| MenuItem::Action {
                command,
                label: navalia_shell::names::display_name(path).replace('&', "&&"),
                checked: false,
                enabled: true,
                // A missing icon costs only the icon, not the shortcut.
                icon: navalia_shell::icons::load_icon(path, SHORTCUT_ICON)
                    .ok()
                    .map(MenuIcon::Image),
            })
            .collect();
        if !items.is_empty() {
            items.push(MenuItem::Separator);
        }
        items.extend([
            MenuItem::action_with_glyph(CMD_TOGGLE_HIDING, hiding, hiding_glyph),
            // A monitor.
            MenuItem::action_with_glyph(CMD_SHOW_DESKTOP, text().show_desktop, '\u{E7F4}'),
            MenuItem::Separator,
            // A pulse line, as on Task Manager's own icon.
            MenuItem::action_with_glyph(CMD_TASK_MANAGER, text().task_manager, '\u{E9D9}'),
            // A screen with a bar along its bottom.
            MenuItem::action_with_glyph(CMD_TASKBAR_SETTINGS, text().taskbar_settings, '\u{E90E}'),
            MenuItem::Separator,
            // A gear.
            MenuItem::action_with_glyph(CMD_SETTINGS, text().settings, '\u{E713}'),
            MenuItem::Separator,
            // A power button.
            MenuItem::action_with_glyph(CMD_QUIT_DOCK, text().quit_dock, '\u{E7E8}'),
        ]);
        Outside::Menu(MenuRequest {
            gfx: self.gfx.clone(),
            target: MenuTarget::Dock,
            items,
            anchor,
            placement,
            dark,
        })
    }

    /// Right-click prepares the menu for the item under the cursor, or the dock
    /// menu when over empty space or a divider.
    pub(super) fn on_right_click(&mut self) -> Result<Option<Outside>> {
        if self.menu_open {
            return Ok(None);
        }
        self.close_group_view();
        if self.pointer_at_click()?.is_none() {
            return Ok(None);
        }
        let Some(stage) = &self.stage else {
            return Ok(None);
        };
        let state = magnify(
            &stage.layout,
            self.cursor,
            self.amount.value,
            &stage.magnifier,
        );
        let target_entry = self.hovered.and_then(|index| {
            let entry = self.entries.get(index)?;
            Some((entry.id.clone()?, entry.role, *state.rects.get(index)?))
        });
        let gap = (stage.gap / 2.0).round() as i32;
        let stage_placement = stage.menu_placement();

        match target_entry {
            Some((id, role, rect)) => {
                let windows = self.windows_of(&id);
                let anchor = stage.beside(rect, gap);
                let (items, end_task, jump) = self.entry_menu(&id, role, &windows);
                Ok(Some(Outside::Menu(MenuRequest {
                    gfx: self.gfx.clone(),
                    target: MenuTarget::Entry {
                        id,
                        role,
                        windows,
                        end_task,
                        jump,
                    },
                    items,
                    anchor,
                    placement: stage_placement,
                    dark: !crate::appearance::light(),
                })))
            }
            None => {
                let anchor = stage.beside(
                    Rect {
                        x: self.cursor,
                        y: 0.0,
                        width: 0.0,
                        height: stage.layout.height,
                    },
                    gap,
                );
                Ok(Some(self.dock_context_menu(
                    anchor,
                    stage_placement,
                    !crate::appearance::light(),
                )))
            }
        }
    }

    /// The menu of a dock item, the app's prepared End Task and what its jump
    /// list entries open (see `CMD_JUMP`).
    pub(super) fn entry_menu(
        &self,
        id: &str,
        role: Role,
        windows: &[isize],
    ) -> (
        Vec<MenuItem>,
        Option<PreparedEndTask>,
        Vec<jumplist::Target>,
    ) {
        let is_file = !id.starts_with("shell:") && !id.starts_with("::");
        let t = text();
        let mut items = Vec::new();
        let mut jump = Vec::new();
        let end_task = if role == Role::App && id != explorer_id() {
            PreparedEndTask::capture(id, windows, &self.windows)
        } else {
            None
        };
        match role {
            Role::App => {
                // The app's jump list first, as on the taskbar.
                let groups = if self.config.jump_lists {
                    jumplist::for_dock_item(id, windows)
                } else {
                    Vec::new()
                };
                for group in groups {
                    items.push(MenuItem::Header(match group.section {
                        jumplist::Section::Pinned => t.jump_pinned.to_owned(),
                        jumplist::Section::Frequent => t.jump_frequent.to_owned(),
                        jumplist::Section::Recent => t.jump_recent.to_owned(),
                        jumplist::Section::Tasks => t.jump_tasks.to_owned(),
                        jumplist::Section::Custom(name) => shorten(&name, MENU_TITLE_CHARS),
                    }));
                    for entry in group.entries {
                        match entry {
                            jumplist::Entry::Item {
                                label,
                                target,
                                icon,
                            } => {
                                items.push(MenuItem::Action {
                                    command: CMD_JUMP + jump.len() as u32,
                                    label: shorten(&label, MENU_TITLE_CHARS).replace('&', "&&"),
                                    checked: false,
                                    enabled: true,
                                    icon: icon.map(MenuIcon::Image),
                                });
                                jump.push(target);
                            }
                            jumplist::Entry::Separator => items.push(MenuItem::Separator),
                        }
                    }
                }
                if !items.is_empty() {
                    items.push(MenuItem::Separator);
                }
                let jump_rows = items.len();
                for (index, &hwnd) in windows.iter().take(MENU_WINDOWS).enumerate() {
                    let title = tracker::title(hwnd);
                    if !title.is_empty() {
                        items.push(MenuItem::action(
                            CMD_WINDOW + index as u32,
                            shorten(&title, MENU_TITLE_CHARS).replace('&', "&&"),
                        ));
                    }
                }
                if items.len() > jump_rows {
                    items.push(MenuItem::Separator);
                }
                let open = if windows.is_empty() {
                    t.open
                } else {
                    t.new_window
                };
                items.push(MenuItem::action_with_glyph(
                    CMD_OPEN,
                    open,
                    if windows.is_empty() {
                        GLYPH_OPEN
                    } else {
                        GLYPH_NEW_WINDOW
                    },
                ));
                if id != explorer_id() {
                    // Named for what a click does: a kept app is taken off.
                    items.push(if self.roster.is_pinned(id) {
                        MenuItem::action_with_glyph(CMD_TOGGLE_PIN, t.remove_from_dock, GLYPH_UNPIN)
                    } else {
                        MenuItem::action_with_glyph(CMD_TOGGLE_PIN, t.keep_in_dock, GLYPH_PIN)
                    });
                }
                // A recent app can be dismissed while recent apps stay on.
                if windows.is_empty() && self.roster.recent().iter().any(|recent| recent == id) {
                    items.push(MenuItem::action_with_glyph(
                        CMD_FORGET_RECENT,
                        t.remove_from_dock,
                        GLYPH_REMOVE,
                    ));
                }
                if is_file {
                    items.push(MenuItem::action_with_glyph(
                        CMD_RUN_AS_ADMIN,
                        t.run_as_admin,
                        GLYPH_ADMIN,
                    ));
                    items.push(MenuItem::action_with_glyph(
                        CMD_REVEAL,
                        t.show_in_explorer,
                        GLYPH_REVEAL,
                    ));
                }
                if !windows.is_empty() {
                    items.push(MenuItem::Separator);
                    items.push(MenuItem::action_with_glyph(
                        CMD_QUIT_APP,
                        t.quit_app,
                        GLYPH_QUIT,
                    ));
                    if id != explorer_id() {
                        items.push(MenuItem::Action {
                            command: CMD_END_TASK,
                            label: t.end_task.into(),
                            checked: false,
                            enabled: end_task.is_some(),
                            icon: Some(MenuIcon::Glyph(GLYPH_END_TASK)),
                        });
                    }
                }
            }
            Role::Group => {
                items.push(MenuItem::action_with_glyph(CMD_OPEN, t.open, GLYPH_OPEN));
                items.push(MenuItem::Separator);
                items.push(MenuItem::action_with_glyph(
                    CMD_UNGROUP,
                    t.ungroup,
                    GLYPH_UNGROUP,
                ));
            }
            Role::Start => items.push(MenuItem::action_with_glyph(CMD_OPEN, t.open, GLYPH_OPEN)),
            Role::Window => {
                items.push(MenuItem::action_with_glyph(CMD_OPEN, t.open, GLYPH_OPEN));
                items.push(MenuItem::Separator);
                items.push(MenuItem::action_with_glyph(
                    CMD_CLOSE_WINDOW,
                    t.close_window,
                    GLYPH_CLOSE,
                ));
            }
            Role::Folder => {
                items.push(MenuItem::action_with_glyph(CMD_OPEN, t.open, GLYPH_OPEN));
                items.push(MenuItem::action_with_glyph(
                    CMD_REVEAL,
                    t.show_in_explorer,
                    GLYPH_REVEAL,
                ));
            }
            // The folder is chosen in Settings, so changing it opens them.
            Role::Shortcuts => {
                items.push(MenuItem::action_with_glyph(CMD_OPEN, t.open, GLYPH_OPEN));
                items.push(MenuItem::action_with_glyph(
                    CMD_SETTINGS,
                    t.change_folder,
                    GLYPH_CHANGE_FOLDER,
                ));
                items.push(MenuItem::Separator);
                items.push(MenuItem::action_with_glyph(
                    CMD_REMOVE_FOLDER,
                    t.remove_from_dock,
                    GLYPH_REMOVE,
                ));
            }
            Role::Trash => {
                items.push(MenuItem::action_with_glyph(CMD_OPEN, t.open, GLYPH_OPEN));
                items.push(MenuItem::Separator);
                items.push(MenuItem::Action {
                    command: CMD_EMPTY_BIN,
                    label: t.empty_bin.into(),
                    checked: false,
                    enabled: self.bin_full,
                    icon: Some(MenuIcon::Glyph(GLYPH_EMPTY_BIN)),
                });
            }
        }
        if fixed_item_preference(role).is_some() {
            items.push(MenuItem::Separator);
            items.push(MenuItem::action_with_glyph(
                CMD_HIDE_FIXED,
                t.remove_from_dock,
                GLYPH_REMOVE,
            ));
        }
        (items, end_task, jump)
    }

    pub(super) fn on_command(
        &mut self,
        target: MenuTarget,
        command: u32,
    ) -> Result<Option<Outside>> {
        let MenuTarget::Entry {
            id,
            role,
            windows,
            end_task,
            jump,
        } = target
        else {
            return match command {
                CMD_QUIT_DOCK => Ok(Some(Outside::QuitDock)),
                CMD_TOGGLE_HIDING => self.toggle_hiding().map(|()| None),
                CMD_SHOW_DESKTOP => Ok(Some(Outside::ShowDesktop)),
                CMD_TASK_MANAGER => Ok(Some(Outside::Open("taskmgr.exe".into()))),
                CMD_TASKBAR_SETTINGS => Ok(Some(Outside::Open("ms-settings:taskbar".into()))),
                CMD_SETTINGS => Ok(Some(Outside::OpenSettings)),
                _ => Ok(command
                    .checked_sub(CMD_SHORTCUT)
                    .and_then(|index| self.config.menu_shortcuts.get(index as usize))
                    .map(|path| Outside::Open(path.clone()))),
            };
        };
        Ok(match command {
            CMD_OPEN if role == Role::Group => {
                self.open_group_view(&id)?;
                None
            }
            // The group's apps go back to the dock, in its place.
            CMD_UNGROUP => {
                self.close_group_view();
                self.roster.dissolve(&id);
                save_settings(&self.roster, &self.config);
                self.refresh()?;
                None
            }
            CMD_OPEN if role == Role::Start => Some(Outside::OpenStart),
            CMD_OPEN if role == Role::Window => {
                window_of(&id).and_then(|hwnd| self.activating(vec![hwnd]))
            }
            CMD_CLOSE_WINDOW => {
                launcher::close(&window_of(&id).into_iter().collect::<Vec<_>>());
                None
            }
            CMD_SETTINGS => Some(Outside::OpenSettings),
            CMD_HIDE_FIXED => {
                let saved = hide_fixed_item(&navalia_config::default_path(), role)?;
                self.config.show_start = saved.show_start;
                self.config.show_downloads = saved.show_downloads;
                self.config.show_trash = saved.show_trash;
                self.refresh()?;
                None
            }
            CMD_FORGET_RECENT => {
                if self.roster.forget_recent(&id) {
                    save_settings(&self.roster, &self.config);
                    self.refresh()?;
                }
                None
            }
            CMD_REMOVE_FOLDER => {
                if let Err(error) = forget_shortcuts_folder(&self.config) {
                    navalia_shell::log::line(&format!("{error}"));
                }
                self.config.shortcuts_folder = None;
                self.refresh()?;
                None
            }
            CMD_OPEN => {
                if role == Role::App {
                    self.start_bounce(id.clone(), None);
                }
                Some(Outside::Open(id))
            }
            CMD_TOGGLE_PIN => {
                // Unpinning here also unpins on the Windows taskbar, as there is
                // only one taskbar for the user. Pinning cannot go the other way.
                let on_taskbar = self
                    .config
                    .taskbar_pins
                    .as_ref()
                    .is_some_and(|pins| pins.contains(&id));
                let unpinning = self.roster.is_pinned(&id);
                if unpinning {
                    self.roster.unpin(&id);
                    pins::forget_shortcut(&id);
                } else {
                    self.roster.pin(&id);
                }
                save_settings(&self.roster, &self.config);
                self.refresh()?;
                (unpinning && on_taskbar).then_some(Outside::UnpinFromTaskbar(id))
            }
            CMD_RUN_AS_ADMIN => Some(Outside::OpenAsAdmin(id)),
            CMD_REVEAL => Some(Outside::Reveal(id)),
            CMD_QUIT_APP => {
                launcher::close(&windows);
                None
            }
            CMD_END_TASK => end_task.map(Outside::EndTask),
            CMD_EMPTY_BIN => Some(Outside::EmptyBin),
            command if command >= CMD_JUMP => {
                let target = jump.into_iter().nth((command - CMD_JUMP) as usize);
                target.map(|target| {
                    self.start_bounce(id.clone(), None);
                    Outside::OpenJump {
                        target,
                        program: id,
                    }
                })
            }
            window => {
                let index = window.checked_sub(CMD_WINDOW).map(|index| index as usize);
                index
                    .and_then(|index| windows.get(index))
                    .and_then(|&hwnd| self.activating(vec![hwnd]))
            }
        })
    }
}
