//! Persisted dock preferences, pinned apps and menu-bar coordination.

use std::{
    env,
    path::Path,
    sync::{
        Mutex, MutexGuard, OnceLock, PoisonError,
        mpsc::{SyncSender, sync_channel},
    },
    thread,
};

use anyhow::{Context, Result};
use navalia_config::{Config, DockGroup};
use navalia_core::{
    frame::DockEdge,
    roster::{Group, Roster},
};
use navalia_shell::{
    pins::{app_exists, taskbar_pins, taskbar_pins_if_readable},
    system::primary_monitor,
    tracker::{self, normalize_id},
};

use crate::{
    menubar::{AiUsageSettings, MenuBar, MenuBarWidgets},
    strings,
};

use super::{App, Role};

pub(super) fn explorer_id() -> String {
    static EXPLORER: OnceLock<String> = OnceLock::new();
    EXPLORER
        .get_or_init(|| {
            normalize_id(&format!(
                "{}\\explorer.exe",
                env::var("WINDIR").unwrap_or_default()
            ))
        })
        .clone()
}

/// Saved settings or, on first launch, the defaults with the apps pinned to
/// the Windows taskbar.
pub(super) fn load_config() -> Config {
    let path = navalia_config::default_path();
    match navalia_config::load_or_recover(&path) {
        Ok(Some(config)) => config,
        Ok(None) => {
            let pins = taskbar_pins();
            let config = Config {
                pinned: pins.clone(),
                taskbar_pins: Some(pins),
                ..Config::default()
            };
            match navalia_config::update(&path, |saved| Ok(saved.unwrap_or_else(|| config.clone())))
            {
                Ok(saved) => saved,
                Err(error) => {
                    navalia_shell::log::line(&format!("{error}"));
                    config
                }
            }
        }
        Err(error) => {
            // Damaged with no usable backup. Do not overwrite it here; the
            // next save keeps a `.damaged` copy for the user to repair.
            navalia_shell::log::line(&format!("{error}; using the defaults"));
            Config::default()
        }
    }
}

/// Apply only Explorer's built-in pin, preserving the order of all other apps.
pub(super) fn apply_explorer_pin(roster: &mut Roster, pinned: bool) {
    let explorer = explorer_id();
    if pinned {
        let before = roster.pinned().iter().find(|id| **id != explorer).cloned();
        roster.pin_before(&explorer, before.as_deref());
    } else {
        roster.unpin(&explorer);
        roster.forget_recent(&explorer);
    }
}

pub(super) fn roster_from(config: &Config) -> Roster {
    let explorer = explorer_id();
    let mut pinned = config.pinned.clone();
    pinned.retain(|id| *id != explorer);
    let groups = config
        .groups
        .iter()
        .map(|group| Group {
            id: group.id.clone(),
            apps: group
                .apps
                .iter()
                .filter(|id| **id != explorer)
                .cloned()
                .collect(),
        })
        .collect();
    let mut roster = Roster::new(pinned, config.recent.clone()).with_groups(groups);
    apply_explorer_pin(&mut roster, config.pin_explorer);
    roster
}

/// The recent apps waiting to be written, if any.
static UNSAVED_RECENTS: Mutex<Option<(Roster, Config)>> = Mutex::new(None);
/// Held through each save, so an older roster never lands on top of a newer one.
static SAVING: Mutex<()> = Mutex::new(());

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Saves the recent apps without holding up the dock: the file is flushed to
/// disk, which takes 15 ms on a fast one, and they change whenever an app that
/// is not pinned closes, in the middle of the dock's animation.
pub(super) fn save_recents_soon(roster: &Roster, config: &Config) {
    static WRITER: OnceLock<Option<SyncSender<()>>> = OnceLock::new();
    let writer = WRITER.get_or_init(|| {
        let (wake, woken) = sync_channel(1);
        thread::Builder::new()
            .name("navalia-recents".into())
            .spawn(move || {
                for () in woken {
                    flush_recents();
                }
            })
            .ok()
            .map(|_| wake)
    });
    *lock(&UNSAVED_RECENTS) = Some((roster.clone(), config.clone()));
    match writer {
        // Full: the worker is about to look anyway.
        Some(writer) => drop(writer.try_send(())),
        None => flush_recents(),
    }
}

/// Writes the recent apps still waiting; also called as the dock exits.
pub fn flush_recents() {
    let _saving = lock(&SAVING);
    let unsaved = lock(&UNSAVED_RECENTS).take();
    if let Some((roster, config)) = unsaved
        && let Err(error) = save_recents(&navalia_config::default_path(), &roster, &config)
    {
        navalia_shell::log::line(&format!("could not save the recent apps: {error:#}"));
    }
}

/// Changes only the recent apps in the settings file.
fn save_recents(path: &Path, roster: &Roster, config: &Config) -> Result<()> {
    navalia_config::update(path, |saved| {
        let mut saved = saved.unwrap_or_else(|| with_roster(config.clone(), roster));
        saved.recent = roster.recent().to_vec();
        Ok(saved)
    })?;
    Ok(())
}

fn with_roster(mut config: Config, roster: &Roster) -> Config {
    config.pinned = roster.pinned().to_vec();
    config.groups = roster
        .groups()
        .iter()
        .map(|group| DockGroup {
            id: group.id.clone(),
            apps: group.apps.clone(),
        })
        .collect();
    config.recent = roster.recent().to_vec();
    config
}

pub(super) fn save_settings(roster: &Roster, config: &Config) {
    if let Err(error) = save_dock_config(&navalia_config::default_path(), roster, config, false) {
        navalia_shell::log::line(&format!("could not save the dock: {error:#}"));
    }
}

pub(super) fn save_dock_config(
    path: &Path,
    roster: &Roster,
    config: &Config,
    toggle_hide: bool,
) -> Result<Config> {
    let _saving = lock(&SAVING);
    let saved = navalia_config::update(path, |saved| {
        let mut saved = with_roster(saved.unwrap_or_else(|| config.clone()), roster);
        saved.taskbar_pins.clone_from(&config.taskbar_pins);
        if toggle_hide {
            let enable = !saved.hides_automatically();
            saved.auto_hide = enable;
            saved.smart_hide = false;
            saved.menu_bar_auto_hide = enable;
            saved.menu_bar_smart_hide = false;
        }
        Ok(saved)
    })?;
    // This save had the recent apps too.
    *lock(&UNSAVED_RECENTS) = None;
    Ok(saved)
}

/// Takes the shortcuts folder out of the dock. Only that preference changes
/// on disk: Settings owns the others and may have changed them since.
pub(super) fn forget_shortcuts_folder(config: &Config) -> Result<()> {
    navalia_config::update(&navalia_config::default_path(), |saved| {
        let mut saved = saved.unwrap_or_else(|| config.clone());
        saved.shortcuts_folder = None;
        Ok(saved)
    })?;
    Ok(())
}

pub(super) fn fixed_item_preference(role: Role) -> Option<&'static str> {
    match role {
        Role::Start => Some("showStart"),
        Role::Folder => Some("showDownloads"),
        Role::Trash => Some("showTrash"),
        _ => None,
    }
}

/// Hides only the shortcut. No folder, file or Windows pin is removed.
pub(super) fn hide_fixed_item(path: &std::path::Path, role: Role) -> Result<Config> {
    let key = fixed_item_preference(role).context("the item is not a fixed shortcut")?;
    let patch = serde_json::Map::from_iter([(key.to_owned(), serde_json::Value::Bool(false))]);
    Ok(navalia_config::update_preferences(path, patch)?)
}

/// Adds `key` to the hidden menu bar icons in the saved settings.
pub(super) fn hide_menu_bar_item(path: &Path, key: &str) -> Result<Config> {
    Ok(navalia_config::update(path, |saved| {
        let mut saved = saved.unwrap_or_default();
        if !saved.menu_bar_hidden_items.iter().any(|item| item == key) {
            saved.menu_bar_hidden_items.push(key.to_owned());
        }
        Ok(saved)
    })?)
}

/// Takes `item` off the shelf in the saved settings.
pub(super) fn remove_shelf_item(path: &Path, item: &str) -> Result<Config> {
    Ok(navalia_config::update(path, |saved| {
        let mut saved = saved.unwrap_or_default();
        saved
            .menu_bar_shelf
            .retain(|entry| entry.to_lowercase() != item.to_lowercase());
        Ok(saved)
    })?)
}

impl App {
    /// Takes an item the user right-clicked off the shelf, and remembers it.
    pub(super) fn remove_shelf_item(&mut self, item: &str) -> Result<()> {
        let saved = remove_shelf_item(&navalia_config::default_path(), item)?;
        self.config.menu_bar_shelf = saved.menu_bar_shelf;
        if self.config.menu_bar_shelf_enabled
            && let Some(bar) = &mut self.menubar
        {
            bar.set_shelf(&self.gfx, &self.config.menu_bar_shelf)?;
        }
        Ok(())
    }

    pub(super) fn show_tray_icon(&mut self, key: String) -> Result<()> {
        let saved = navalia_config::update(&navalia_config::default_path(), |saved| {
            let mut saved = saved.unwrap_or_default();
            saved.menu_bar_hidden_items.retain(|entry| entry != &key);
            saved.menu_bar_tray_order.retain(|entry| entry != &key);
            saved.menu_bar_tray_order.insert(0, key);
            Ok(saved)
        })?;
        self.config.menu_bar_hidden_items = saved.menu_bar_hidden_items;
        self.config.menu_bar_tray_order = saved.menu_bar_tray_order;
        if let Some(bar) = &mut self.menubar {
            bar.begin_batch();
            let applied = bar
                .set_tray_order(&self.gfx, &self.config.menu_bar_tray_order)
                .and_then(|()| bar.set_hidden_items(&self.gfx, &self.config.menu_bar_hidden_items));
            let flushed = bar.end_batch(&self.gfx);
            applied.and(flushed)?;
        }
        Ok(())
    }

    /// Places the bar's tray icons in this order, showing any that was hidden.
    pub(super) fn reorder_tray_icons(&mut self, mut order: Vec<String>) -> Result<()> {
        let saved = navalia_config::update(&navalia_config::default_path(), |saved| {
            let mut saved = saved.unwrap_or_default();
            saved
                .menu_bar_hidden_items
                .retain(|key| !order.contains(key));
            let previous = std::mem::take(&mut saved.menu_bar_tray_order);
            for key in previous {
                if !order.contains(&key) {
                    order.push(key);
                }
            }
            saved.menu_bar_tray_order = order;
            Ok(saved)
        })?;
        self.config.menu_bar_hidden_items = saved.menu_bar_hidden_items;
        self.config.menu_bar_tray_order = saved.menu_bar_tray_order;
        if let Some(bar) = &mut self.menubar {
            bar.begin_batch();
            let applied = bar
                .set_tray_order(&self.gfx, &self.config.menu_bar_tray_order)
                .and_then(|()| bar.set_hidden_items(&self.gfx, &self.config.menu_bar_hidden_items));
            let flushed = bar.end_batch(&self.gfx);
            applied.and(flushed)?;
        }
        Ok(())
    }

    /// Hides a menu bar icon the user right-clicked, and remembers it.
    pub(super) fn hide_menu_bar_item(&mut self, key: &str) -> Result<()> {
        let saved = hide_menu_bar_item(&navalia_config::default_path(), key)?;
        self.config.menu_bar_hidden_items = saved.menu_bar_hidden_items;
        if let Some(bar) = &mut self.menubar {
            bar.set_hidden_items(&self.gfx, &self.config.menu_bar_hidden_items)?;
        }
        Ok(())
    }

    /// The settings app saved a change: read it and apply what differs.
    pub(super) fn reload_config(&mut self) -> Result<()> {
        self.close_group_view();
        let Ok(Some(saved)) = navalia_config::load_or_recover(&navalia_config::default_path())
        else {
            return Ok(());
        };
        // Pinned and recent apps belong to the dock; the settings app only
        // changes the rest.
        let config = Config {
            pinned: self.config.pinned.clone(),
            groups: self.config.groups.clone(),
            recent: self.config.recent.clone(),
            taskbar_pins: self.config.taskbar_pins.clone(),
            ..saved
        };
        if config == self.config {
            return Ok(());
        }
        self.stop_mascot();
        if config.language != self.config.language {
            strings::set_language(config.language);
            // Labels are drawn text: redraw them in the new language and force
            // a stage rebuild since `StageKey` does not carry `language`.
            self.assets_for = (0.0, false, 0, DockEdge::Bottom, false);
            self.stage = None;
        }
        // The dock and the menu bar key their looks on it: `refresh` redraws both.
        crate::appearance::set(config.appearance);
        crate::appearance::set_menu_bar(config.menu_bar_appearance);
        crate::appearance::set_taskbar(&config);
        if !config.genie {
            self.restore_transitions();
            self.snapshots.clear();
        }
        let hiding_changed = config.auto_hide != self.config.auto_hide
            || config.smart_hide != self.config.smart_hide;
        let workspaces_changed = config.show_other_workspaces != self.config.show_other_workspaces;
        let moved = config.dock_position != self.config.dock_position;
        apply_explorer_pin(&mut self.roster, config.pin_explorer);
        self.slide.omega = config.dock_auto_hide_speed.omega();
        self.config = config;
        if moved {
            // A hidden dock comes out of its new edge on every display.
            self.apply_edge_settings();
        }
        // Updates may have been turned on or off, and the break reminder.
        self.schedule_update();
        self.sync_break_timer();
        self.sync_taskband();
        if workspaces_changed {
            self.sync()?;
        }
        self.sync_thumbnails();
        self.apply_menu_bar_setting();
        self.calm_windows();
        self.refresh()?;
        if hiding_changed {
            // refresh has recomputed overlap for the new policy and geometry.
            self.hide_if_unused()?;
        }
        self.sync_badge_visuals()?;
        self.render()
    }

    /// Adds the apps pinned to the Windows taskbar that the dock does not
    /// have yet, in the taskbar's order, after the dock's own pins. Nothing is
    /// removed or reordered: the dock imports them by itself only the first
    /// time it runs, and pins the user removed since then stay removed until
    /// they ask for this.
    /// Brings pins and unpins made on the Windows taskbar to the dock, as if
    /// it were the taskbar: what was pinned there is pinned here, what was
    /// unpinned there is unpinned here. Apps pinned only in the dock stay.
    /// Windows offers no way to do the reverse (pin to the taskbar).
    pub(super) fn sync_taskbar_pins(&mut self) -> Result<()> {
        let pruned = self.prune_missing_apps();
        let Some(current) = taskbar_pins_if_readable() else {
            if pruned {
                save_settings(&self.roster, &self.config);
                return self.refresh();
            }
            return Ok(());
        };
        let Some(previous) = self.config.taskbar_pins.replace(current.clone()) else {
            // First look since this feature: keep the dock as the user left it,
            // but add the Store apps pinned in Windows. Versions before 0.1.7
            // could not import them, so their absence was never a choice; on
            // Windows 10 most default pins (Store, Mail) are Store apps.
            for id in current
                .iter()
                .filter(|id| id.starts_with("shell:AppsFolder\\"))
            {
                self.roster.pin(id);
            }
            save_settings(&self.roster, &self.config);
            return self.refresh();
        };
        if previous == current {
            if pruned {
                save_settings(&self.roster, &self.config);
                return self.refresh();
            }
            return Ok(());
        }
        for id in current.iter().filter(|id| !previous.contains(id)) {
            self.roster.pin(id);
        }
        for id in previous.iter().filter(|id| !current.contains(id)) {
            self.roster.unpin(id);
        }
        apply_explorer_pin(&mut self.roster, self.config.pin_explorer);
        save_settings(&self.roster, &self.config);
        self.refresh()
    }

    /// Removes apps that were uninstalled, so no broken icon stays behind, as
    /// the Windows taskbar drops them: pinned apps (in groups too) and recent
    /// apps (issue #25). Returns whether anything changed.
    pub(super) fn prune_missing_apps(&mut self) -> bool {
        let missing: Vec<String> = self
            .roster
            .pinned_apps()
            .into_iter()
            .filter(|id| !app_exists(id))
            .collect();
        for id in &missing {
            self.roster.unpin(id);
        }
        let gone: Vec<String> = self
            .roster
            .recent()
            .iter()
            .filter(|id| !app_exists(id))
            .cloned()
            .collect();
        for id in &gone {
            self.roster.forget_recent(id);
        }
        !missing.is_empty() || !gone.is_empty()
    }

    pub(super) fn toggle_hiding(&mut self) -> Result<()> {
        let saved = save_dock_config(
            &navalia_config::default_path(),
            &self.roster,
            &self.config,
            true,
        )?;
        self.config.auto_hide = saved.auto_hide;
        self.config.smart_hide = saved.smart_hide;
        self.config.menu_bar_auto_hide = saved.menu_bar_auto_hide;
        self.config.menu_bar_smart_hide = saved.menu_bar_smart_hide;
        self.apply_menu_bar_setting();
        self.refresh()?;
        self.hide_if_unused()?;
        self.update_fullscreen()
    }

    /// Hides the dock while the foreground window covers the entire screen and
    /// shows it again when it no longer does.
    /// Creates or removes the menu bar to match the settings.
    pub(super) fn apply_menu_bar_setting(&mut self) {
        let widgets = MenuBarWidgets {
            island_style: self.config.menu_bar_island_style,
            notifications: self.config.menu_bar_notifications,
            system_monitor: self.config.menu_bar_system_monitor,
        };
        if !self.config.menu_bar {
            self.menubar = None;
        } else if self.menubar.is_none() {
            self.menubar = MenuBar::create(
                &self.gfx,
                self.config.ai_usage,
                self.config.menu_bar_auto_hide,
                widgets,
            )
            .inspect_err(|error| navalia_shell::log::line(&format!("menu bar: {error:#}")))
            .ok();
            // Its tray host starts empty; show Navalia's own icon there too.
            if self.menubar.is_some() {
                crate::notify_icon::announce_again();
            }
        }
        if let Some(bar) = &mut self.menubar {
            bar.set_defer_hidden_builds(true);
            bar.begin_batch();
            bar.set_clock_target(self.config.menu_bar_clock_target.as_deref());
            let usage_settings = AiUsageSettings {
                position: self.config.ai_usage_position,
                interval_minutes: self.config.ai_usage_interval_minutes,
                only_running: self.config.ai_usage_only_running,
                providers: self.config.ai_usage_providers.clone(),
            };
            let covered = primary_monitor()
                .is_some_and(|monitor| tracker::foreground_is_fullscreen(monitor.screen));
            let applied = bar
                .set_auto_hide(self.config.menu_bar_auto_hide)
                .and_then(|()| bar.set_smart_hide(self.config.menu_bar_smart_hide))
                .and_then(|()| {
                    bar.set_usage_settings(&self.gfx, self.config.ai_usage, usage_settings)
                })
                .and_then(|()| bar.set_widgets(&self.gfx, widgets))
                .and_then(|()| bar.set_hidden_items(&self.gfx, &self.config.menu_bar_hidden_items))
                .and_then(|()| bar.set_tray_order(&self.gfx, &self.config.menu_bar_tray_order))
                .and_then(|()| {
                    let shelf = if self.config.menu_bar_shelf_enabled {
                        self.config.menu_bar_shelf.as_slice()
                    } else {
                        &[]
                    };
                    bar.set_shelf(&self.gfx, shelf)
                })
                .and_then(|()| {
                    bar.set_accessories_enabled(&self.gfx, self.config.accessory_battery)
                })
                .and_then(|()| bar.set_visible(!covered));
            let flushed = bar.end_batch(&self.gfx);
            for error in [applied.err(), flushed.err()].into_iter().flatten() {
                navalia_shell::log::line(&format!("menu bar: {error:#}"));
            }
        }
        self.apply_edge_settings();
    }
}

#[cfg(test)]
mod dock_preferences_tests {
    use super::super::visibility::rects_overlap;
    use super::*;
    use navalia_config::DockDensity;
    use navalia_core::{
        layout::{ItemKind, Metrics, layout},
        spring::Spring,
    };
    use windows::Win32::Foundation::RECT;

    #[test]
    fn dock_menu_toggles_the_selected_mode_without_creating_combined_policies() -> Result<()> {
        for (auto_hide, smart_hide) in [(false, false), (true, false), (false, true), (true, true)]
        {
            let path = std::env::temp_dir().join(format!(
                "navalia-hide-menu-{}-{auto_hide}-{smart_hide}.json",
                std::process::id()
            ));
            let config = Config {
                auto_hide,
                smart_hide,
                icon_size: 64,
                ..Config::default()
            };
            navalia_config::save(&path, &config)?;
            let snapshot = Config::default(); // The latest saved choice wins over a stale view.
            let saved = save_dock_config(&path, &Roster::default(), &snapshot, true)?;
            let expected_hide = !(auto_hide || smart_hide);
            assert_eq!(
                (
                    saved.auto_hide,
                    saved.smart_hide,
                    saved.menu_bar_auto_hide,
                    saved.menu_bar_smart_hide
                ),
                (expected_hide, false, expected_hide, false)
            );
            assert_eq!(saved.icon_size, 64);
            let untouched = save_dock_config(&path, &Roster::default(), &snapshot, false)?;
            assert_eq!(
                (untouched.auto_hide, untouched.smart_hide),
                (saved.auto_hide, saved.smart_hide)
            );
            std::fs::remove_file(path)?;
        }
        Ok(())
    }

    #[test]
    fn saving_recent_apps_leaves_every_other_setting_as_saved() -> Result<()> {
        let path =
            std::env::temp_dir().join(format!("navalia-recents-{}.json", std::process::id()));
        let saved = Config {
            pinned: vec!["pinned.exe".into()],
            icon_size: 64,
            ..Config::default()
        };
        navalia_config::save(&path, &saved)?;
        let roster = Roster::new(vec!["other.exe".into()], vec!["closed.exe".into()]);
        save_recents(&path, &roster, &Config::default())?;
        let after = navalia_config::load(&path)?.context("saved settings")?;
        assert_eq!(after.recent, ["closed.exe"]);
        assert_eq!((after.pinned, after.icon_size), (saved.pinned, 64));
        std::fs::remove_file(&path)?;
        // Without a file, the whole dock is saved, not only the recent apps.
        save_recents(&path, &roster, &Config::default())?;
        let after = navalia_config::load(&path)?.context("new settings")?;
        assert_eq!(after.pinned, ["other.exe"]);
        assert_eq!(after.recent, ["closed.exe"]);
        std::fs::remove_file(path)?;
        Ok(())
    }

    #[test]
    fn intelligent_hiding_requires_real_overlap_on_every_dock_edge() {
        let screen = RECT {
            left: -1600,
            top: -200,
            right: 0,
            bottom: 800,
        };
        for dock in [
            RECT {
                left: -1200,
                top: 710,
                right: -400,
                bottom: 790,
            },
            RECT {
                left: -1590,
                top: 0,
                right: -1510,
                bottom: 600,
            },
            RECT {
                left: -90,
                top: 0,
                right: -10,
                bottom: 600,
            },
        ] {
            assert!(rects_overlap(dock, screen));
            assert!(!rects_overlap(
                dock,
                RECT {
                    left: 10,
                    top: 0,
                    right: 810,
                    bottom: 700
                }
            ));
            assert!(!rects_overlap(
                dock,
                RECT {
                    left: dock.right,
                    top: dock.top,
                    right: dock.right + 10,
                    bottom: dock.bottom
                }
            ));
            assert!(!rects_overlap(
                dock,
                RECT {
                    left: dock.left + 1,
                    right: dock.left + 1,
                    top: dock.top,
                    bottom: dock.bottom
                }
            ));
        }
    }

    #[test]
    fn removing_fixed_shortcuts_preserves_folders_pins_and_other_preferences() -> Result<()> {
        struct Fixture(std::path::PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
                let _ = std::fs::remove_file(self.0.with_extension("json.lock"));
            }
        }
        let file = Fixture(env::temp_dir().join(format!(
            "navalia-fixed-shortcuts-{}.json",
            std::process::id()
        )));
        let initial = Config {
            pinned: vec!["editor".into()],
            shortcuts_folder: Some("C:\\Projects".into()),
            mascot: false,
            ..Config::default()
        };
        navalia_config::save(&file.0, &initial)?;
        let downloads = hide_fixed_item(&file.0, Role::Folder)?;
        assert!(!downloads.show_downloads);
        assert!(downloads.show_trash && downloads.show_start);
        hide_fixed_item(&file.0, Role::Trash)?;
        let saved = hide_fixed_item(&file.0, Role::Start)?;
        assert!(!saved.show_downloads && !saved.show_trash && !saved.show_start);
        assert_eq!(saved.pinned, initial.pinned);
        assert_eq!(saved.shortcuts_folder, initial.shortcuts_folder);
        assert!(!saved.mascot);
        let before = std::fs::read(&file.0)?;
        assert!(hide_fixed_item(&file.0, Role::App).is_err());
        assert_eq!(std::fs::read(&file.0)?, before);
        Ok(())
    }

    #[test]
    fn explorer_preference_preserves_other_pins_and_follows_open_windows() {
        let explorer = explorer_id();
        let config = Config {
            pinned: vec!["editor".into(), explorer.clone(), "browser".into()],
            pin_explorer: false,
            ..Config::default()
        };
        let mut roster = roster_from(&config);
        assert_eq!(roster.pinned(), ["editor", "browser"]);
        assert!(!roster.apps().iter().any(|app| app.id == explorer));
        roster.sync(["editor", explorer.as_str()]);
        assert!(roster.is_running(&explorer) && !roster.is_pinned(&explorer));
        apply_explorer_pin(&mut roster, true);
        assert_eq!(roster.pinned(), [explorer.as_str(), "editor", "browser"]);
        apply_explorer_pin(&mut roster, false);
        assert!(roster.is_running(&explorer) && !roster.is_pinned(&explorer));
        roster.sync(["editor"]);
        apply_explorer_pin(&mut roster, false);
        assert!(!roster.apps().iter().any(|app| app.id == explorer));
        assert!(!roster.recent().contains(&explorer));
    }

    #[test]
    fn density_changes_dimensions_without_changing_icon_size() {
        let mut widths = Vec::new();
        for density in [
            DockDensity::Compact,
            DockDensity::Normal,
            DockDensity::Spacious,
        ] {
            let (gap, padding) = density.spacing();
            let metrics = Metrics {
                icon: 64.0,
                gap,
                padding,
                ..Metrics::DEFAULT
            };
            let result = layout(&[ItemKind::Icon; 3], &metrics);
            assert!(result.slots.iter().all(|slot| slot.rect.width == 64.0));
            widths.push(result.width);
        }
        assert!(widths.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn auto_hide_presets_keep_the_original_speed_as_default() {
        use navalia_config::DockAutoHideSpeed;
        let progress = |speed: DockAutoHideSpeed| {
            let mut spring = Spring::at(1.0, speed.omega());
            spring.target = 0.0;
            for _ in 0..12 {
                spring.step(1.0 / 120.0);
            }
            spring.value
        };
        assert!(progress(DockAutoHideSpeed::Smooth) > progress(DockAutoHideSpeed::Normal));
        assert!(progress(DockAutoHideSpeed::Normal) > progress(DockAutoHideSpeed::Fast));
        assert_eq!(DockAutoHideSpeed::default().omega(), 24.0);
    }
}
