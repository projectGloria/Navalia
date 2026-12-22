//! DPI/theme-aware icon and label cache; bounded shell asset delivery.

use std::time::{Duration, Instant};

use anyhow::Result;
use navalia_core::frame::DockEdge;
use navalia_shell::{
    icons::{IconImage, LiveIcon},
    recycle_bin, tracker,
};
use windows::Win32::UI::WindowsAndMessaging::SetTimer;

use crate::{assets::fallback_name, strings::text};

use super::{
    App, Asset, GROUP_LABEL_CHARS, LIVE_ICON_TIMER, LiveIconCheck, Role, START_ID,
    WINDOW_TITLE_CHARS, preferences::explorer_id, shorten, window_of,
};

const LIVE_ICON_COOLDOWN: Duration = Duration::from_millis(150);

impl App {
    /// `wanted` is the pixel side icons are drawn at: their magnified size.
    pub(super) fn prepare_assets(&mut self, wanted: u32, scale: f32, light: bool, edge: DockEdge) {
        let show_labels = self.config.show_hover_labels;
        if self.assets_for != (scale, light, wanted, edge, show_labels) {
            self.assets.clear();
            self.remove_label = None;
            self.placeholder = None;
            self.assets_for = (scale, light, wanted, edge, show_labels);
        }
        if self.remove_label.is_none() {
            self.remove_label = self.gfx.label_brush(text().remove, scale, light, edge).ok();
        }
        if self.placeholder.is_none() {
            self.placeholder = self.gfx.placeholder_brush(wanted, light).ok();
        }
        let mut drop_ready: Vec<(String, &'static str)> = Vec::new();
        for entry in &self.entries {
            let Some(id) = entry.id.as_ref() else {
                continue;
            };
            if entry.role == Role::Group {
                if self
                    .assets
                    .get(id)
                    .is_some_and(|asset| asset.drawn_for == entry.members)
                {
                    continue;
                }
                // Every app is asked for, not only the four on the tile: the
                // unfolded group shows them all.
                for member in &entry.members {
                    let _ = self.icons.get(member, "");
                }
                let images: Vec<Option<&IconImage>> = entry
                    .members
                    .iter()
                    .take(4)
                    .map(|member| self.icons.peek(member, "").map(|visual| &visual.icon))
                    .collect();
                let icon = self
                    .gfx
                    .group_brush(wanted, &images, entry.members.len(), light)
                    .inspect_err(|error| {
                        navalia_shell::log::line(&format!("group icon `{id}`: {error:#}"));
                    })
                    .ok()
                    .or_else(|| self.placeholder.clone());
                let label = if show_labels {
                    let names: Vec<String> = entry
                        .members
                        .iter()
                        .map(|member| {
                            self.icons
                                .peek(member, "")
                                .map_or_else(|| fallback_name(member), |visual| visual.name.clone())
                        })
                        .collect();
                    self.gfx
                        .label_brush(
                            &shorten(&names.join(", "), GROUP_LABEL_CHARS),
                            scale,
                            light,
                            edge,
                        )
                        .inspect_err(|error| {
                            navalia_shell::log::line(&format!("group label `{id}`: {error:#}"));
                        })
                        .ok()
                } else {
                    None
                };
                self.assets.insert(
                    id.clone(),
                    Asset {
                        icon,
                        label,
                        drawn_for: entry.members.clone(),
                    },
                );
                continue;
            }
            let variant = if id == recycle_bin::PARSING_NAME {
                if self.bin_full {
                    recycle_bin::FULL
                } else {
                    recycle_bin::EMPTY
                }
            } else {
                ""
            };
            if self.assets.contains_key(id) {
                if id != START_ID && window_of(id).is_none() {
                    self.icons.request_if_missing(id, variant);
                }
                continue;
            }
            if let Some(hwnd) = window_of(id) {
                let label = if show_labels {
                    let title = shorten(&tracker::title(hwnd), WINDOW_TITLE_CHARS);
                    self.gfx.label_brush(&title, scale, light, edge).ok()
                } else {
                    None
                };
                self.assets.insert(
                    id.clone(),
                    Asset {
                        icon: None,
                        label,
                        drawn_for: Vec::new(),
                    },
                );
                continue;
            }
            if id == START_ID {
                let icon = start_icon().and_then(|image| self.gfx.icon_brush(image, wanted).ok());
                let label = show_labels
                    .then(|| self.gfx.label_brush(text().start, scale, light, edge).ok())
                    .flatten();
                self.assets.insert(
                    id.clone(),
                    Asset {
                        icon,
                        label,
                        drawn_for: Vec::new(),
                    },
                );
                continue;
            }
            let visual = self.icons.get(id, variant);
            // A missing icon should not prevent the rest of the dock from rendering.
            let live_image = self
                .live_icons
                .get(id)
                .filter(|_| self.windows.iter().any(|window| window.app_id == *id))
                .map(|(_, image)| image);
            let icon = live_image
                .or_else(|| visual.map(|visual| &visual.icon))
                .and_then(|image| {
                    self.gfx
                        .icon_brush(image, wanted)
                        .inspect_err(|error| {
                            navalia_shell::log::line(&format!("icon `{id}`: {error:#}"));
                        })
                        .ok()
                })
                .or_else(|| self.placeholder.clone());
            let label = if show_labels {
                let name = visual.map_or_else(|| fallback_name(id), |visual| visual.name.clone());
                self.gfx
                    .label_brush(&name, scale, light, edge)
                    .inspect_err(|error| {
                        navalia_shell::log::line(&format!("label `{id}`: {error:#}"));
                    })
                    .ok()
            } else {
                None
            };
            let uploaded_icon = visual.is_some();
            self.assets.insert(
                id.clone(),
                Asset {
                    icon,
                    label,
                    drawn_for: Vec::new(),
                },
            );
            if uploaded_icon {
                drop_ready.push((id.clone(), variant));
            }
        }
        for (id, variant) in drop_ready {
            let in_group = self
                .entries
                .iter()
                .any(|entry| entry.role == Role::Group && entry.members.contains(&id));
            if !in_group {
                self.icons.drop_pixels(&id, variant);
            }
        }
        let entries = &self.entries;
        self.assets
            .retain(|id, _| entries.iter().any(|entry| entry.id.as_ref() == Some(id)));
        let windows = &self.windows;
        let explorer = explorer_id();
        // The apps in groups keep their icons: their group's tile and its
        // unfolded view draw them.
        self.icons.retain(|id| {
            id == explorer
                || entries.iter().any(|entry| {
                    entry.id.as_deref() == Some(id) || entry.members.iter().any(|app| app == id)
                })
                || windows.iter().any(|window| window.app_id == id)
        });
    }

    pub(super) fn assets_ready(&mut self) -> Result<()> {
        let loaded = self.icons.collect();
        if loaded.is_empty() {
            return Ok(());
        }
        for id in &loaded {
            self.assets.remove(id);
        }
        // A group's tile and label show its apps' icons and names.
        let groups: Vec<String> = self
            .entries
            .iter()
            .filter(|entry| entry.members.iter().any(|app| loaded.contains(app)))
            .filter_map(|entry| entry.id.clone())
            .collect();
        for id in &groups {
            self.assets.remove(id);
        }
        // When hover labels are off and a stage is already built, swap the
        // updated icon brushes in place instead of rebuilding the entire scene.
        let (scale, light, wanted, edge, show_labels) = self.assets_for;
        if self.stage.is_some() && !show_labels && wanted > 0 {
            self.prepare_assets(wanted, scale, light, edge);
            if let Some(stage) = &mut self.stage {
                for (index, entry) in self.entries.iter().enumerate() {
                    let Some(id) = entry.id.as_ref() else {
                        continue;
                    };
                    if loaded.contains(id) || groups.contains(id) {
                        let brush = self.assets.get(id).and_then(|asset| asset.icon.as_ref());
                        stage.scene.set_slot_icon(index, brush)?;
                    }
                }
            }
            return Ok(());
        }
        self.stage = None;
        self.refresh()
    }

    fn schedule_live_icon_check(&self) {
        let next_due = self
            .live_icon_checks
            .values()
            .filter(|check| check.again)
            .map(|check| check.asked + LIVE_ICON_COOLDOWN)
            .min();
        if let Some(due) = next_due {
            let wait = due.saturating_duration_since(Instant::now());
            // SAFETY: The dock owns this timer on its visual window.
            unsafe {
                SetTimer(
                    Some(self.visual),
                    LIVE_ICON_TIMER,
                    wait.as_millis() as u32 + 1,
                    None,
                )
            };
        }
    }

    pub(super) fn flush_live_icon_checks(&mut self) {
        let due: Vec<_> = self
            .live_icon_checks
            .iter()
            .filter(|(_, check)| check.again && check.asked.elapsed() >= LIVE_ICON_COOLDOWN)
            .map(|(&hwnd, _)| hwnd)
            .collect();
        for hwnd in due {
            self.check_live_icon(hwnd);
        }
        self.schedule_live_icon_check();
    }

    /// Asks the worker for a window's icon, at most once per cooldown; the
    /// answer comes to [`live_icons_ready`](Self::live_icons_ready).
    pub(super) fn check_live_icon(&mut self, hwnd: isize) {
        let Some(window) = self.windows.iter().find(|window| window.hwnd == hwnd) else {
            self.live_icon_checks.remove(&hwnd);
            return;
        };
        let handle = match self.live_icon_checks.get_mut(&hwnd) {
            Some(check) if check.asked.elapsed() < LIVE_ICON_COOLDOWN => {
                if !check.again {
                    check.again = true;
                    self.schedule_live_icon_check();
                }
                return;
            }
            Some(check) => check.handle,
            None => None,
        };
        self.live_reader.ask(hwnd, &window.app_id, handle);
        self.live_icon_checks.insert(
            hwnd,
            LiveIconCheck {
                asked: Instant::now(),
                again: false,
                handle,
            },
        );
    }

    /// Follows the open windows: forgets the icons of closed ones, and asks
    /// for those of new ones.
    pub(super) fn sync_live_icons(&mut self) -> Result<()> {
        let windows = &self.windows;
        self.live_icon_checks
            .retain(|hwnd, _| windows.iter().any(|window| window.hwnd == *hwnd));
        let closed: Vec<String> = self
            .live_icons
            .iter()
            .filter(|(_, (hwnd, _))| !windows.iter().any(|window| window.hwnd == *hwnd))
            .map(|(id, _)| id.clone())
            .collect();
        for id in &closed {
            self.live_icons.remove(id);
            // Another window of the app may have an icon of its own too.
            self.live_icon_checks.retain(|hwnd, _| {
                !windows
                    .iter()
                    .any(|window| window.hwnd == *hwnd && window.app_id == *id)
            });
        }
        let unknown: Vec<isize> = windows
            .iter()
            .map(|window| window.hwnd)
            .filter(|hwnd| !self.live_icon_checks.contains_key(hwnd))
            .collect();
        for hwnd in unknown {
            self.check_live_icon(hwnd);
        }
        for id in &closed {
            self.redraw_app_icon(id)?;
        }
        Ok(())
    }

    pub(super) fn live_icons_ready(&mut self) -> Result<()> {
        for answer in self.live_reader.answers() {
            // The window may have closed, and its handle been reused, since.
            if !self
                .windows
                .iter()
                .any(|window| window.hwnd == answer.hwnd && window.app_id == answer.app_id)
            {
                continue;
            }
            let (handle, image) = match answer.icon {
                LiveIcon::Unchanged => continue,
                LiveIcon::Own(handle) => (handle, None),
                LiveIcon::Different(handle, image) => (handle, Some(image)),
            };
            if let Some(check) = self.live_icon_checks.get_mut(&answer.hwnd) {
                check.handle = Some(handle);
            }
            let shown = self.live_icons.get(&answer.app_id);
            let changed = match &image {
                Some(image) => shown.is_none_or(|(_, shown)| shown != image),
                // The app's usual icon again; another window's stays.
                None => shown.is_some_and(|(hwnd, _)| *hwnd == answer.hwnd),
            };
            match image {
                Some(image) => {
                    self.live_icons
                        .insert(answer.app_id.clone(), (answer.hwnd, image));
                }
                None if changed => {
                    self.live_icons.remove(&answer.app_id);
                }
                None => {}
            }
            if changed {
                self.redraw_app_icon(&answer.app_id)?;
            }
        }
        Ok(())
    }

    /// Swaps an app's icon in place, without rebuilding the dock.
    fn redraw_app_icon(&mut self, app_id: &str) -> Result<()> {
        if !self
            .entries
            .iter()
            .any(|entry| entry.id.as_deref() == Some(app_id))
        {
            // In a group or gone: the dock draws no icon for it.
            return Ok(());
        }
        let wanted = self.assets_for.2;
        let live = self.live_icons.get(app_id).map(|(_, image)| image);
        let Some(image) = live.or_else(|| self.icons.get(app_id, "").map(|visual| &visual.icon))
        else {
            // Its own icon is being read again; `assets_ready` draws it then.
            return Ok(());
        };
        if wanted == 0 {
            return Ok(());
        }
        let brush = self.gfx.icon_brush(image, wanted)?;
        if let Some(stage) = &mut self.stage {
            for (index, entry) in self.entries.iter().enumerate() {
                if entry.id.as_deref() == Some(app_id) {
                    stage.scene.set_slot_icon(index, Some(&brush))?;
                }
            }
        }
        if let Some(asset) = self.assets.get_mut(app_id) {
            asset.icon = Some(brush);
        }
        self.icons.drop_pixels(app_id, "");
        Ok(())
    }
}

fn start_icon() -> Option<&'static navalia_shell::icons::IconImage> {
    static START_ICON: std::sync::OnceLock<Option<navalia_shell::icons::IconImage>> =
        std::sync::OnceLock::new();
    START_ICON
        .get_or_init(|| {
            navalia_shell::imagery::decode(
                include_bytes!("../../../../assets/start-icon.png"),
                256,
                2_000_000,
            )
        })
        .as_ref()
}

#[cfg(test)]
mod start_icon_tests {
    use super::start_icon;
    use anyhow::{Context, Result};

    #[test]
    fn start_icon_decodes_embedded_png() -> Result<()> {
        let icon = start_icon().context("embedded start-icon.png should decode")?;
        assert_eq!((icon.width, icon.height), (256, 256));
        assert_eq!(icon.bgra.len(), 256 * 256 * 4);
        Ok(())
    }
}
