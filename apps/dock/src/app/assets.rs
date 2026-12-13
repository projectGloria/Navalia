//! DPI/theme-aware icon and label cache; bounded shell asset delivery.

use std::time::{Duration, Instant};

use anyhow::Result;
use navalia_core::frame::DockEdge;
use navalia_shell::{icons::IconImage, recycle_bin, tracker};
use windows::Win32::UI::WindowsAndMessaging::SetTimer;

use crate::{assets::fallback_name, strings::text};

use super::{
    App, Asset, GROUP_LABEL_CHARS, LIVE_ICON_TIMER, Role, START_ID, WINDOW_TITLE_CHARS,
    preferences::explorer_id, shorten, window_of,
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
                    let side = wanted.min(image.width);
                    self.gfx
                        .icon_brush(image, side)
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
            .filter(|(_, pending)| *pending)
            .map(|(checked, _)| *checked + LIVE_ICON_COOLDOWN)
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

    pub(super) fn flush_live_icon_checks(&mut self) -> Result<()> {
        let due: Vec<_> = self
            .live_icon_checks
            .iter()
            .filter(|(_, (checked, pending))| *pending && checked.elapsed() >= LIVE_ICON_COOLDOWN)
            .map(|(&hwnd, _)| hwnd)
            .collect();
        let mut result = Ok(());
        for hwnd in due {
            result = result.and(self.refresh_live_icon(hwnd));
        }
        self.schedule_live_icon_check();
        result
    }

    pub(super) fn refresh_live_icon(&mut self, hwnd: isize) -> Result<()> {
        let Some(app_id) = self
            .windows
            .iter()
            .find(|window| window.hwnd == hwnd)
            .map(|window| window.app_id.clone())
        else {
            self.live_icon_checks.remove(&hwnd);
            return Ok(());
        };
        if let Some((checked, pending)) = self.live_icon_checks.get_mut(&hwnd)
            && checked.elapsed() < LIVE_ICON_COOLDOWN
        {
            if !*pending {
                *pending = true;
                self.schedule_live_icon_check();
            }
            return Ok(());
        }
        self.live_icon_checks.insert(hwnd, (Instant::now(), false));
        let cached_hicon = self.live_icons.get(&app_id).map(|(hicon, _)| *hicon);
        let Some((hicon, image)) =
            navalia_shell::icons::dynamic_window_icon_if_changed(hwnd, cached_hicon)
        else {
            return Ok(());
        };
        if self
            .live_icons
            .get(&app_id)
            .is_some_and(|(old_hicon, old_img)| *old_hicon == hicon && *old_img == image)
        {
            return Ok(());
        }
        self.live_icons.insert(app_id.clone(), (hicon, image));
        let in_group = self
            .entries
            .iter()
            .any(|entry| entry.role == Role::Group && entry.members.contains(&app_id));
        let wanted = self.assets_for.2;
        if !in_group
            && wanted > 0
            && let Some(stage) = &mut self.stage
            && let Some(asset) = self.assets.get_mut(&app_id)
            && let Some((_, image)) = self.live_icons.get(&app_id)
            && self
                .entries
                .iter()
                .any(|entry| entry.id.as_deref() == Some(app_id.as_str()))
        {
            let side = wanted.min(image.width);
            if let Ok(brush) = self.gfx.icon_brush(image, side) {
                for (index, entry) in self.entries.iter().enumerate() {
                    if entry.id.as_deref() == Some(app_id.as_str()) {
                        stage.scene.set_slot_icon(index, Some(&brush))?;
                    }
                }
                asset.icon = Some(brush);
                return Ok(());
            }
        }
        self.assets.remove(&app_id);
        self.stage = None;
        self.refresh()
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
