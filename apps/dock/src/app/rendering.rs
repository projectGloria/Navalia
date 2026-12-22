//! Dock composition, layout and frame rendering on the existing UI thread.

use std::time::Instant;

use anyhow::{Context, Result};
use navalia_core::{
    bounce,
    frame::{DockEdge, Frame as DockFrame},
    layout::{ItemKind, Metrics, layout},
    magnify::{Magnifier, magnify, magnify_into},
};
use navalia_shell::{
    appbar::Edge,
    power, recycle_bin,
    system::{animations_enabled, primary_monitor},
};
use windows::Win32::{
    Foundation::RECT,
    UI::WindowsAndMessaging::{
        HWND_TOPMOST, IsWindowVisible, KillTimer, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetTimer,
        SetWindowPos,
    },
};

use crate::scene::{Drag, Frame, Scene, SceneInput, SlotContent, Theme};

use super::{
    App, BADGE_CORNER, BOUNCE_HEIGHT, ENTER_HALO, Entry, FLOAT_MARGIN, HOVER_LABEL_TIMER,
    LABEL_ROOM, LEAVE_HALO, RANGE_IN_ICONS, REORDER_DURATION, REVEAL_STRIP, ReorderMotion, Role,
    SHADOW_ROOM, SIDE_LABEL_MAX, START_ID, Stage, StageKey, TRIM_DELAY_MS, TRIM_TIMER, place,
    window_id, window_of,
};

/// Let the bottom backdrop cover the maximized frame and the adjacent
/// one-pixel highlight some apps draw inside it. AppBar uses physical pixels.
/// Use the configured style so clearing the desktop never resizes windows.
fn reserved_depth(strip: i32, edge: DockEdge, style: navalia_config::TaskbarStyle) -> i32 {
    if edge == DockEdge::Bottom && style != navalia_config::TaskbarStyle::Clear {
        (strip - 2).max(0)
    } else {
        strip
    }
}

impl App {
    /// List of items: apps, recents, Downloads, and recycle bin, separated into
    /// sections as in macOS.
    pub(super) fn current_entries(&self) -> Vec<Entry> {
        let separator = || Entry {
            kind: ItemKind::Separator,
            id: None,
            role: Role::Folder,
            window_count: 0,
            running: false,
            members: Vec::new(),
        };
        let icon = |id: &str, role: Role, running: bool| Entry {
            kind: ItemKind::Icon,
            id: Some(id.to_owned()),
            role,
            window_count: if role == Role::App {
                self.window_count(id)
            } else {
                0
            },
            running,
            members: Vec::new(),
        };

        let mut entries: Vec<Entry> = self
            .roster
            .apps()
            .iter()
            .map(|app| match self.roster.group(&app.id) {
                Some(group) => Entry {
                    members: group.apps.clone(),
                    ..icon(&app.id, Role::Group, app.running)
                },
                None => icon(&app.id, Role::App, app.running),
            })
            .collect();
        if self.config.show_start {
            entries.insert(0, icon(START_ID, Role::Start, false));
        }
        if self.config.show_recents && !self.roster.recent().is_empty() {
            entries.push(separator());
            entries.extend(
                self.roster
                    .recent()
                    .iter()
                    .map(|id| icon(id, Role::App, false)),
            );
        }
        entries.push(separator());
        // Unless "show minimized windows" is on, minimized windows hide in
        // their app's icon instead of getting a thumbnail here.
        if self.config.show_minimized {
            entries.extend(
                self.minimized
                    .iter()
                    .map(|&hwnd| icon(&window_id(hwnd), Role::Window, false)),
            );
        }
        if let Some(folder) = &self.config.shortcuts_folder {
            entries.push(icon(folder, Role::Shortcuts, false));
        }
        if self.config.show_downloads
            && let Some(downloads) = &self.downloads
        {
            entries.push(icon(downloads, Role::Folder, false));
        }
        if self.config.show_trash {
            entries.push(icon(recycle_bin::PARSING_NAME, Role::Trash, false));
        }
        // Hiding fixed items can leave a section empty. Never leave loose dividers.
        let mut previous_separator = true;
        entries.retain(|entry| {
            let separator = entry.kind == ItemKind::Separator;
            let keep = !separator || !previous_separator;
            previous_separator = separator;
            keep
        });
        while entries
            .last()
            .is_some_and(|entry| entry.kind == ItemKind::Separator)
        {
            entries.pop();
        }
        entries
    }

    /// A wallpaper change does not change scene keys. Refresh the host samples
    /// in place, preserving magnification, drag state and open panels.
    pub(super) fn refresh_backdrops(&mut self) -> Result<()> {
        if let Some(stage) = &self.stage {
            self.gfx.refresh_backdrops(&stage.scene.root)?;
        }
        if let Some(bar) = &self.menubar {
            bar.refresh_backdrops(&self.gfx)?;
        }
        if let Some(group) = &self.group_view {
            group.refresh_backdrops(&self.gfx)?;
        }
        Ok(())
    }

    /// Recalculates sizes, positions, and scene for the current state. Does
    /// nothing if the scene inputs are unchanged, since many Windows notifications
    /// do not affect the dock.
    /// The taskbar's style as drawn now: clear on an empty desktop when the
    /// user asked for it.
    pub(super) fn taskbar_style(&self) -> navalia_config::TaskbarStyle {
        if self.taskbar_cleared {
            navalia_config::TaskbarStyle::Clear
        } else {
            self.config.taskbar_style
        }
    }

    pub(super) fn refresh(&mut self) -> Result<()> {
        // The bar draws once, however many of its inputs the new scene changes.
        if let Some(bar) = &mut self.menubar {
            bar.begin_batch();
        }
        let reservation = self.rebuild();
        if let Some(bar) = &mut self.menubar
            && let Err(error) = bar.end_batch(&self.gfx)
        {
            crate::recovery::graphics_error(&error);
            navalia_shell::log::line(&format!("menu bar: {error:#}"));
        }
        // Last: reserving space is a synchronous call to Explorer (40-60 ms
        // measured), and the dock is already on screen meanwhile.
        if let (Some((side, screen, strip)), Some(appbar)) = (reservation?, &mut self.appbar) {
            appbar.reserve(side, screen, strip);
        }
        Ok(())
    }

    /// Rebuilds the scene if its inputs changed, and gives the edge, screen and
    /// depth to reserve for it; `None` when nothing changed.
    fn rebuild(&mut self) -> Result<Option<(Edge, RECT, i32)>> {
        if self.stage.is_none()
            && let Some(bar) = &mut self.menubar
            && let Err(error) = bar.refresh(&self.gfx)
        {
            crate::recovery::graphics_error(&error);
            navalia_shell::log::line(&format!("menu bar refresh: {error:#}"));
        }
        let monitor = self
            .dock_monitor()
            .context("could not query the dock monitor")?;
        let edge = self.position();
        let key = StageKey {
            screen: monitor.screen,
            edge,
            top_inset: self.menu_bar_inset(monitor.screen, edge),
            scale: monitor.scale,
            look: crate::appearance::current(),
            bin_full: self.bin_full,
            auto_hide: self.config.auto_hide,
            smart_hide: self.config.smart_hide,
            taskbar_style: self.taskbar_style(),
            taskbar_color: self.config.taskbar_rgb(),
            has_menubar: self.menubar.is_some(),
            icon_size: self.config.icon_size,
            density: self.config.dock_density,
            max_scale: self.config.max_scale(),
            indicators: self.config.show_indicators,
            entries: self.current_entries(),
        };
        if self.stage.as_ref().is_some_and(|stage| stage.key == key) {
            return Ok(None);
        }
        // An unfolded group shows its apps as they were: it closes if they changed.
        if let Some(view) = &self.group_view
            && self
                .roster
                .group(&view.group_id)
                .is_none_or(|group| group.apps.as_slice() != view.apps())
        {
            self.close_group_view();
        }

        let scale = monitor.scale;
        let max_scale = key.max_scale;
        let (gap, padding) = key.density.spacing();
        let mut metrics = Metrics {
            icon: key.icon_size as f32,
            gap,
            padding,
            ..Metrics::DEFAULT
        }
        .scaled(scale);
        let theme = Theme::new(key.look);
        let px = |logical: f32| (logical * scale).round();
        let screen = monitor.screen;
        let screen_width = (screen.right - screen.left) as f32;
        // On a side, the dock runs down the height left under the menu bar.
        let span_start = (screen.top + key.top_inset) as f32;
        let length_room = if edge.is_vertical() {
            screen.bottom as f32 - span_start
        } else {
            screen_width
        };
        let kinds: Vec<ItemKind> = key.entries.iter().map(|entry| entry.kind).collect();
        let mut dock = layout(&kinds, &metrics);
        let available = (length_room - 2.0 * px(FLOAT_MARGIN)).max(1.0);
        // A side dock often fills the height. Magnified, it spreads by up to
        // half its growth past each end, which would put the first icon
        // under the menu bar and the last off screen: room is kept for it.
        // It scales with the icons, so one ratio fits both exactly.
        let spread = if edge.is_vertical() {
            Magnifier {
                range: RANGE_IN_ICONS * (metrics.icon + metrics.gap),
                max_scale,
            }
            .max_growth()
        } else {
            0.0
        };
        if dock.width + spread > available {
            // Keep the roster reachable on a smaller display without
            // changing the user's saved icon size.
            metrics = metrics.scaled(available / (dock.width + spread));
            dock = layout(&kinds, &metrics);
        }
        dock.width = dock.width.round();
        dock.height = dock.height.round();

        self.entries = key.entries.clone();
        self.prepare_assets(
            (metrics.icon * max_scale).round().max(1.0) as u32,
            scale,
            theme.light,
            edge,
        );

        let magnifier = Magnifier {
            range: RANGE_IN_ICONS * (metrics.icon + metrics.gap),
            max_scale,
        };

        let side_growth = (magnifier.max_growth() / 2.0).ceil();
        let rise = (metrics.icon * (max_scale - 1.0)).ceil();

        // Position relative to the screen, not the work area; the work area
        // already excludes the strip reserved by the dock.
        let margin = px(FLOAT_MARGIN);
        let centred = span_start + ((length_room - dock.width) / 2.0).round();
        let (dock_x, dock_y) = match edge {
            DockEdge::Bottom => (
                screen.left as f32 + ((screen_width - dock.width) / 2.0).round(),
                screen.bottom as f32 - margin - dock.height,
            ),
            DockEdge::Left => (screen.left as f32 + margin, centred),
            DockEdge::Right => (screen.right as f32 - margin - dock.height, centred),
        };
        let frame = DockFrame::new(edge, (dock_x, dock_y), dock.height);
        // A hidden dock leaves the whole screen to maximized windows.
        let strip = if self.config.hides_automatically() {
            0
        } else {
            (dock.height + 2.0 * margin) as i32
        };
        // The resting dock's box on screen: across the edge it is as deep as
        // the layout is tall.
        let (box_width, box_height) = if edge.is_vertical() {
            (dock.height, dock.width)
        } else {
            (dock.width, dock.height)
        };
        let (dock_right, dock_bottom) = (dock_x + box_width, dock_y + box_height);
        // Room around the dock, in its own terms: before and after it along
        // the edge, inward (where icons grow and labels show) and outward.
        // Outward never passes the screen edge: a display beyond it must not
        // receive the sliding dock or its mouse input while it slides.
        let zone = move |before: f32, inward: f32, after: f32, outward: f32| match edge {
            DockEdge::Bottom => RECT {
                left: (dock_x - before) as i32,
                top: (dock_y - inward) as i32,
                right: (dock_right + after) as i32,
                bottom: ((dock_bottom + outward) as i32).min(screen.bottom),
            },
            DockEdge::Left => RECT {
                left: ((dock_x - outward) as i32).max(screen.left),
                top: (dock_y - before) as i32,
                right: (dock_right + inward) as i32,
                bottom: (dock_bottom + after) as i32,
            },
            DockEdge::Right => RECT {
                left: (dock_x - inward) as i32,
                top: (dock_y - before) as i32,
                right: ((dock_right + outward) as i32).min(screen.right),
                bottom: (dock_bottom + after) as i32,
            },
        };

        let room = px(SHADOW_ROOM);
        // Labels show inward of the icon: above it on the bottom, beside it
        // on a side, where they need their full width.
        let label_room = if edge.is_vertical() {
            let widest = self
                .assets
                .values()
                .filter_map(|asset| asset.label.as_ref())
                .chain(&self.remove_label)
                .map(|label| label.width)
                .fold(0.0_f32, f32::max);
            px(12.0) + widest.min(px(SIDE_LABEL_MAX))
        } else {
            px(LABEL_ROOM)
        };
        let (room_x, room_top) = (room + side_growth, rise + label_room);
        let mut window_zone = zone(room_x, room_top, room_x, room);
        // Full-screen mode hides the bar and dock without rebuilding the
        // stage, so the backdrop must not depend on it or it stays stale.
        let docked_bottom = !self.config.hides_automatically() && edge == DockEdge::Bottom;
        let backdrop = if docked_bottom {
            crate::menubar::TaskbarBackdrop {
                style: self.taskbar_style(),
                color: self.config.taskbar_rgb(),
                height: strip,
                below_hwnd: self.visual.0 as isize,
                cleared: self.taskbar_cleared,
            }
        } else {
            crate::menubar::TaskbarBackdrop::default()
        };
        let scene_theme = if backdrop.style != navalia_config::TaskbarStyle::Clear
            && let Some(rgb) = backdrop.color
        {
            Theme::new(crate::appearance::Look {
                light: crate::scene::is_light_rgb(rgb),
                ..key.look
            })
        } else {
            theme
        };
        let fallback_backdrop = if self.menubar.is_none()
            && backdrop.style != navalia_config::TaskbarStyle::Clear
            && backdrop.height > 0
        {
            window_zone.left = screen.left;
            window_zone.right = screen.right;
            window_zone.bottom = screen.bottom;
            Some(crate::scene::SceneTaskbarBackdrop {
                style: backdrop.style,
                color: backdrop.color,
                width: (screen.right - screen.left) as f32,
                height: strip as f32,
                y: (screen.bottom - strip - window_zone.top) as f32,
            })
        } else {
            None
        };
        let window_frame = DockFrame::new(
            edge,
            (
                dock_x - window_zone.left as f32,
                dock_y - window_zone.top as f32,
            ),
            dock.height,
        );
        let contents: Vec<SlotContent<'_>> = self
            .entries
            .iter()
            .map(|entry| {
                let asset = entry.id.as_ref().and_then(|id| self.assets.get(id));
                let badge = entry
                    .id
                    .as_deref()
                    .and_then(window_of)
                    .and_then(|hwnd| self.windows.iter().find(|window| window.hwnd == hwnd))
                    .and_then(|window| self.assets.get(&window.app_id))
                    .and_then(|asset| asset.icon.as_ref());
                SlotContent {
                    window_count: entry.window_count,
                    icon: asset.and_then(|asset| asset.icon.as_ref()),
                    label: asset.and_then(|asset| asset.label.as_ref()),
                    running: entry.running && self.config.show_indicators,
                    badge,
                }
            })
            .collect();
        let scene = Scene::build(
            &self.gfx,
            &SceneInput {
                layout: &dock,
                contents: &contents,
                theme: scene_theme,
                scale,
                frame: window_frame,
                remove_label: self.remove_label.as_ref(),
                taskbar_backdrop: fallback_backdrop,
            },
        )?;
        let reorder = self.stage.as_ref().and_then(|previous| {
            // Do not interpolate between monitors or on a theme-only rebuild.
            if self.fullscreen
                || previous.key.screen != key.screen
                || previous.key.edge != key.edge
                || previous.scale != scale
                || previous
                    .key
                    .entries
                    .iter()
                    .map(|entry| &entry.id)
                    .eq(key.entries.iter().map(|entry| &entry.id))
                || !animations_enabled()
            {
                return None;
            }
            let state = magnify(&dock, self.cursor, self.amount.value, &magnifier);
            let offsets: Vec<f32> = key
                .entries
                .iter()
                .zip(&state.rects)
                .map(|(entry, rect)| {
                    let Some(id) = entry.id.as_deref() else {
                        return 0.0;
                    };
                    if self
                        .drag
                        .as_ref()
                        .is_some_and(|drag| drag.id == id && !drag.from_group)
                    {
                        return 0.0;
                    }
                    let Some(index) = previous
                        .key
                        .entries
                        .iter()
                        .position(|entry| entry.id.as_deref() == Some(id))
                    else {
                        return 0.0;
                    };
                    // Start from the currently drawn icon, including any earlier
                    // move still in progress when the user crosses another slot.
                    let along = if edge.is_vertical() { dock_y } else { dock_x };
                    previous.scene.slot_along(index).map_or(0.0, |drawn| {
                        previous.along_origin() + drawn - along - rect.x
                    })
                })
                .collect();
            offsets
                .iter()
                .any(|offset| offset.abs() >= 0.5)
                .then(|| ReorderMotion {
                    started: Instant::now(),
                    offsets,
                })
        });
        self.target.SetRoot(&scene.root)?;

        let (enter, leave) = (px(ENTER_HALO), px(LEAVE_HALO));
        // The bottom bar lives on the primary monitor only; an auto-hiding
        // dock on another screen must not carve its position into it.
        let on_bar_screen =
            primary_monitor().is_some_and(|primary| primary.screen == monitor.screen);
        let dock_cutout = (edge == DockEdge::Bottom && on_bar_screen).then(|| {
            let pad = px(8.0);
            (
                (dock_x - side_growth - pad).floor() as i32,
                (dock_right + side_growth + pad).ceil() as i32,
            )
        });
        if let Some(bar) = &mut self.menubar
            && let Err(error) = bar.set_dock_cutout(&self.gfx, dock_cutout)
        {
            crate::recovery::graphics_error(&error);
            navalia_shell::log::line(&format!("bottom bar cutout: {error:#}"));
        }

        let stage = Stage {
            key,
            window_zone,
            scene,
            reorder,
            magnifier,
            icon: metrics.icon,
            gap: metrics.gap,
            scale,
            frame,
            window_frame,
            rest_zone: zone(enter, enter, enter, enter),
            hover_zone: zone(
                side_growth + leave,
                rise + leave,
                side_growth + leave,
                leave,
            ),
            // The thin strip at the screen edge that reveals a hidden dock,
            // as long as the dock (plus how far its icons spread).
            edge_zone: match edge {
                DockEdge::Bottom => RECT {
                    left: (dock_x - side_growth) as i32,
                    top: screen.bottom - REVEAL_STRIP,
                    right: (dock_right + side_growth) as i32,
                    bottom: screen.bottom,
                },
                DockEdge::Left => RECT {
                    left: screen.left,
                    top: (dock_y - side_growth) as i32,
                    right: screen.left + REVEAL_STRIP,
                    bottom: (dock_bottom + side_growth) as i32,
                },
                DockEdge::Right => RECT {
                    left: screen.right - REVEAL_STRIP,
                    top: (dock_y - side_growth) as i32,
                    right: screen.right,
                    bottom: (dock_bottom + side_growth) as i32,
                },
            },
            slide_distance: dock.height + px(FLOAT_MARGIN) + room,
            layout: dock,
        };
        self.stage = Some(stage);
        self.update_smart_hiding()?;
        self.sync_badge_visuals()?;
        self.place_windows()?;
        if let Some(bar) = &mut self.menubar
            && let Err(error) = bar.set_taskbar_backdrop(&self.gfx, backdrop)
        {
            crate::recovery::graphics_error(&error);
            navalia_shell::log::line(&format!("bottom bar backdrop: {error:#}"));
        }
        self.schedule_trim();
        self.render()?;
        // Auto-hide reserves zero height. Moving the dock must never
        // change the destination monitor's work area.
        let reservation = if self.config.hides_automatically() {
            primary_monitor().map_or(screen, |primary| primary.screen)
        } else {
            screen
        };
        let side = match edge {
            DockEdge::Bottom => Edge::Bottom,
            DockEdge::Left => Edge::Left,
            DockEdge::Right => Edge::Right,
        };
        let reserved_strip = reserved_depth(strip, edge, self.config.taskbar_style);
        Ok(Some((side, reservation, reserved_strip)))
    }

    pub(super) fn place_windows(&self) -> Result<()> {
        let Some(stage) = &self.stage else {
            return Ok(());
        };
        let visible = !self.fullscreen;
        let raise = self.consent_window.is_none();
        place(self.visual, &stage.window_zone, visible, raise)?;
        // Preserve the expanded input area if the cursor is already over the
        // dock (for example, after launching an app with a dock click).
        let input_zone = if self.hovering || self.drag.is_some() {
            &stage.hover_zone
        } else if self.config.hides_automatically() && self.slide.target == 1.0 {
            &stage.edge_zone
        } else {
            &stage.rest_zone
        };
        place(self.input, input_zone, visible, raise)
    }

    /// Lifts the dock and menu bar back above Explorer's auto-hidden taskbar,
    /// which Windows raises over every topmost window while a shell flyout
    /// (quick settings, the clock, hidden icons) is open. Ghosted, it still
    /// covers what is under it, so the icons seemed to vanish for a while.
    pub(super) fn raise_above_taskbar(&mut self) -> Result<()> {
        if self.consent_window.is_some() {
            return Ok(());
        }
        if !self.fullscreen && self.stage.is_some() {
            for hwnd in [self.visual, self.input] {
                // SAFETY: Our own live windows; only their z-order changes.
                unsafe {
                    if IsWindowVisible(hwnd).as_bool() {
                        let _ = SetWindowPos(
                            hwnd,
                            Some(HWND_TOPMOST),
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                        );
                    }
                }
            }
        }
        if let Some(bar) = &self.menubar {
            bar.raise();
        }
        Ok(())
    }

    pub(super) fn schedule_trim(&self) {
        // SAFETY: `self.input` is this live window, and this call runs on its UI thread.
        unsafe { SetTimer(Some(self.input), TRIM_TIMER, TRIM_DELAY_MS, None) };
    }

    pub(super) fn trim_if_idle(&self) {
        if !self.hovering && !self.is_animating() {
            power::trim_memory();
        }
    }

    pub(super) fn render(&mut self) -> Result<()> {
        let Some(stage) = &mut self.stage else {
            return Ok(());
        };
        self.render_dirty = false;
        let mut state = std::mem::take(&mut self.magnified_scratch);
        magnify_into(
            &stage.layout,
            self.cursor,
            self.amount.value,
            &stage.magnifier,
            &mut state,
        );
        let now = Instant::now();
        if let Some(motion) = &stage.reorder {
            let elapsed = now.saturating_duration_since(motion.started);
            if elapsed >= REORDER_DURATION {
                stage.reorder = None;
            } else {
                let remaining = 1.0 - elapsed.as_secs_f32() / REORDER_DURATION.as_secs_f32();
                let ease = remaining * remaining;
                for (rect, offset) in state.rects.iter_mut().zip(&motion.offsets) {
                    rect.x += offset * ease;
                }
            }
        }
        self.hovered = (self.hovering || self.pointed)
            .then(|| state.icon_at(&stage.layout, self.cursor, stage.gap))
            .flatten();

        let bounces = &self.bounces;
        let bounce_peak = stage.icon * BOUNCE_HEIGHT;
        let lift_of = |id: &str| {
            bounces.get(id).map_or(0.0, |bounce| {
                let elapsed = now.duration_since(bounce.start).as_secs_f32();
                bounce::lift(elapsed, bounce_peak)
            })
        };
        // A group bounces for any of its apps (opening, asking for attention).
        let mut lifts = std::mem::take(&mut self.lift_scratch);
        lifts.clear();
        lifts.extend(self.entries.iter().map(|entry| {
            match entry.role {
                Role::Group => entry
                    .members
                    .iter()
                    .map(|app| lift_of(app.as_str()))
                    .fold(0.0, f32::max),
                _ => entry.id.as_deref().map_or(0.0, lift_of),
            }
        }));

        let drag = self.drag.as_ref().and_then(|drag| {
            Some(Drag {
                index: self
                    .entries
                    .iter()
                    .position(|entry| entry.id.as_deref() == Some(drag.id.as_str()))?,
                center: stage.to_dock(drag.point),
                removing: drag.removing,
                ghost: drag.from_group,
            })
        });
        let target = self
            .drag
            .as_ref()
            .and_then(|drag| drag.merge.as_deref())
            .and_then(|merge| {
                self.entries
                    .iter()
                    .position(|entry| entry.id.as_deref() == Some(merge))
            });
        if drag.is_some() {
            self.hovered = None;
        }
        // The open group's name would cover its unfolded apps.
        let open_group = self.group_view.as_ref().and_then(|view| {
            self.entries
                .iter()
                .position(|entry| entry.id.as_deref() == Some(view.group_id.as_str()))
        });
        let raw_hovered = self
            .hovered
            .filter(|&index| !self.menu_open && open_group != Some(index));
        let preview_id = raw_hovered
            .filter(|_| self.press.is_none() && self.hovering)
            .and_then(|index| self.entries.get(index))
            .filter(|entry| entry.window_count > 1)
            .and_then(|entry| entry.id.as_deref());
        // An open menu hides the hover; what it was on still counts after.
        if !self.menu_open && self.preview_for.as_deref() != preview_id {
            self.preview_for = preview_id.map(str::to_owned);
            // SAFETY: The input window owns this one-shot hover timer.
            unsafe {
                let _ = KillTimer(Some(self.input), super::WINDOW_PREVIEW_TIMER);
                if preview_id.is_some() {
                    SetTimer(Some(self.input), super::WINDOW_PREVIEW_TIMER, 1000, None);
                }
            }
        }
        let shown_label = if !self.config.show_hover_labels {
            if self.hover_label_for.is_some() || self.hover_label_ready {
                self.hover_label_for = None;
                self.hover_label_ready = false;
                // SAFETY: `self.input` is our live window on this UI thread.
                unsafe {
                    let _ = KillTimer(Some(self.input), HOVER_LABEL_TIMER);
                }
            }
            None
        } else if self.config.hover_label_delay_ms == 0 {
            if self.hover_label_for != raw_hovered {
                self.hover_label_for = raw_hovered;
                // SAFETY: `self.input` is our live window on this UI thread.
                unsafe {
                    let _ = KillTimer(Some(self.input), HOVER_LABEL_TIMER);
                }
            }
            self.hover_label_ready = raw_hovered.is_some();
            raw_hovered
        } else {
            if raw_hovered != self.hover_label_for {
                self.hover_label_for = raw_hovered;
                self.hover_label_ready = false;
                // SAFETY: `self.input` is our live window on this UI thread.
                unsafe {
                    if raw_hovered.is_some() {
                        SetTimer(
                            Some(self.input),
                            HOVER_LABEL_TIMER,
                            self.config.hover_label_delay_ms,
                            None,
                        );
                    } else {
                        let _ = KillTimer(Some(self.input), HOVER_LABEL_TIMER);
                    }
                }
            }
            self.hover_label_ready.then_some(raw_hovered).flatten()
        };
        let at_rest = self.amount.value == 0.0
            && self.bounces.is_empty()
            && self.slide.is_settled()
            && stage.reorder.is_none()
            && drag.is_none();
        let slide = self.slide.value * stage.slide_distance;
        stage.scene.apply(&Frame {
            state: &state,
            hovered: shown_label,
            lifts: &lifts,
            drag,
            target,
            slide,
            snap: at_rest,
        })?;
        self.lift_scratch = lifts;

        if self.config.show_minimized && !self.minimized.is_empty() {
            let visible = !self.fullscreen;
            for (entry, rect) in self.entries.iter().zip(&state.rects) {
                if let Some(hwnd) = entry.id.as_deref().and_then(window_of) {
                    let box_ = stage.window_frame.rect(*rect);
                    let (slide_x, slide_y) = stage.window_frame.outward(slide);
                    let slot = (box_.x + slide_x, box_.y + slide_y, box_.width, box_.height);
                    let has_badge = self
                        .windows
                        .iter()
                        .find(|window| window.hwnd == hwnd)
                        .and_then(|window| self.assets.get(&window.app_id))
                        .is_some_and(|asset| asset.icon.is_some());
                    let corner = if has_badge { BADGE_CORNER } else { 0.0 };
                    let opacity = match self.flights.iter().find(|flight| flight.hwnd == hwnd) {
                        _ if !visible => 0,
                        Some(flight) => flight.landing_opacity(now),
                        None => 255,
                    };
                    self.thumbnails.place(hwnd, slot, corner, opacity);
                }
            }
        }
        self.magnified_scratch = state;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use navalia_config::TaskbarStyle::{Clear, Frosted, Opaque};

    #[test]
    fn bottom_backdrop_covers_both_frame_rows_without_reserving_hidden_space() {
        for style in [Opaque, Frosted] {
            assert_eq!(reserved_depth(66, DockEdge::Bottom, style), 64);
            assert_eq!(reserved_depth(0, DockEdge::Bottom, style), 0);
            assert_eq!(reserved_depth(1, DockEdge::Bottom, style), 0);
            for edge in [DockEdge::Left, DockEdge::Right] {
                assert_eq!(reserved_depth(66, edge, style), 66);
            }
        }
        assert_eq!(reserved_depth(66, DockEdge::Bottom, Clear), 66);
    }
}
