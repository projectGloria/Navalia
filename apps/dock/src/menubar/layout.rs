use super::*;
use windows::Win32::UI::WindowsAndMessaging::{
    HWND_TOPMOST, IsWindow, IsWindowVisible, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetWindowPos,
};

pub(super) fn volume_percent(span: VolumeTrack, y: f32) -> u8 {
    let height = span.bottom - span.top;
    if height <= 0.0 || !y.is_finite() {
        return 0;
    }
    (((span.bottom - y) / height).clamp(0.0, 1.0) * 100.0).round() as u8
}

#[derive(Clone, Copy)]
pub(super) struct IslandGeometry {
    pub(super) left: f32,
    pub(super) top: f32,
    pub(super) width: f32,
    pub(super) scale: f32,
    pub(super) light: bool,
}

impl IslandGeometry {
    pub(super) fn new(span: Span, top: f32, look: &Look) -> Self {
        Self {
            left: span.left,
            top,
            width: span.width(),
            scale: look.scale,
            light: look.light,
        }
    }

    pub(super) fn hit(
        self,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        action: IslandAction,
    ) -> IslandHit {
        let left = self.left + x;
        let top = self.top + y;
        IslandHit {
            bounds: (left, top, left + width, top + height),
            action,
        }
    }

    pub(super) fn px(self, logical: f32) -> f32 {
        (logical * self.scale).round()
    }
    pub(super) fn ink(self) -> Ink {
        if self.light { Ink::Dark } else { Ink::Light }
    }
    pub(super) fn control_fill(self) -> Color {
        if self.light {
            rgba(0, 0, 0, 18)
        } else {
            rgba(255, 255, 255, 27)
        }
    }
    pub(super) fn border(self) -> Color {
        if self.light {
            rgba(35, 57, 83, 31)
        } else {
            rgba(223, 237, 255, 37)
        }
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn panel_span(trigger: Span, screen_width: f32, desired: f32) -> Span {
    let width = desired.max(trigger.width()).min(screen_width);
    let left = ((trigger.left + trigger.right - width) / 2.0)
        .clamp(0.0, screen_width - width)
        .round();
    Span {
        left,
        right: left + width,
    }
}

/// A panel centred under (or over) its trigger, kept `margin` away from the
/// screen edges when it would otherwise run off them.
pub(super) fn centered_panel_span(
    trigger: Span,
    screen_width: f32,
    desired: f32,
    margin: f32,
) -> Span {
    let centered = panel_span(trigger, screen_width, desired);
    let width = centered.width();
    let left = centered
        .left
        .clamp(margin, (screen_width - margin - width).max(margin))
        .round();
    Span {
        left,
        right: left + width,
    }
}

pub(super) type IslandProvider<'a> = (Provider, &'a ProviderUsage, Color);

pub(super) fn cursor_anchor() -> (i32, i32) {
    let mut point = POINT::default();
    // SAFETY: Writes the cursor position into a local.
    let _ = unsafe { GetCursorPos(&mut point) };
    (point.x, point.y)
}

/// Where `count` icons of `side` go, `gap` apart, centred in `region`; as
/// many as fit, from the first.
pub(super) fn shelf_spans(region: Span, count: usize, side: f32, gap: f32) -> Vec<Span> {
    if count == 0 || side <= 0.0 || region.width() < side {
        return Vec::new();
    }
    let fit = (((region.width() + gap) / (side + gap)).floor() as usize).min(count);
    let total = fit as f32 * side + fit.saturating_sub(1) as f32 * gap;
    let mut left = (region.left + (region.width() - total) / 2.0).round();
    (0..fit)
        .map(|_| {
            let span = Span {
                left,
                right: left + side,
            };
            left += side + gap;
            span
        })
        .collect()
}

pub(super) fn tray_item_spans(
    start_x: f32,
    max_x: f32,
    side: f32,
    gap: f32,
    count: usize,
) -> Vec<(f32, f32)> {
    let mut spans = Vec::new();
    let mut left = start_x;
    for _ in 0..count {
        let right = left + side;
        if right > max_x {
            break;
        }
        spans.push((left, right));
        left = right + gap;
    }
    spans
}

impl MenuBar {
    pub(super) fn reveal_lift(&self) -> f32 {
        (self.bounds.bottom - self.bounds.top) as f32 * 0.3
    }

    fn dock_z_after(&self) -> HWND {
        let dock = HWND(self.taskbar_backdrop.below_hwnd as *mut _);
        // SAFETY: Read-only check on the dock visual handle before using it as z-order anchor.
        if self.taskbar_backdrop.below_hwnd != 0
            && unsafe { IsWindow(Some(dock)).as_bool() && IsWindowVisible(dock).as_bool() }
        {
            dock
        } else {
            HWND_TOPMOST
        }
    }

    /// Puts the bar back on top without moving or showing it. Explorer lifts
    /// its auto-hidden taskbar above every topmost window when a shell flyout
    /// opens, and even ghosted it then covers the bar's icons.
    pub fn raise(&self) {
        // SAFETY: Our own live window; IsWindowVisible only reads its state.
        unsafe {
            if !IsWindowVisible(self.hwnd).as_bool() {
                return;
            }
            let z_after = self.dock_z_after();
            let _ = SetWindowPos(
                self.hwnd,
                Some(z_after),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    pub(super) fn place(&mut self) -> Result<()> {
        let bounds = self.bounds;
        let bar_height = bounds.bottom - bounds.top;
        if bar_height <= 0 {
            return Ok(());
        }
        let hidden = self.auto_hide && !self.revealed;
        if !self.visible || !self.auto_hide {
            self.hide_until = None;
            self.exit_animation = None;
        }
        let on_screen =
            !self.session_locked && self.visible && (!hidden || self.hide_until.is_some());
        let effective_shown = !self.session_locked && self.visible && !hidden;
        if let Some(monitor) = &self.accessories {
            monitor.set_visible(effective_shown);
        }
        self.sync_monitor(effective_shown);
        if effective_shown {
            if !self.clock_timer {
                self.schedule_next_minute();
            }
        } else {
            self.kill_clock_timer();
        }
        if !on_screen {
            // Keep the hidden tree transparent. Restoring opacity here races
            // HWND hiding and flashes its last opaque frame on the next show.
            self.park_surface()?;
        } else if !self.auto_hide {
            self.reset_surface()?;
        }
        let show = if on_screen {
            SWP_SHOWWINDOW
        } else {
            SWP_HIDEWINDOW
        };
        let z_after = self.dock_z_after();
        // SAFETY: Our own live windows.
        unsafe {
            SetWindowPos(
                self.hwnd,
                Some(z_after),
                bounds.left,
                bounds.top,
                bounds.right - bounds.left,
                bar_height,
                SWP_NOACTIVATE | show,
            )?;
            match self.panel_window.filter(|_| on_screen) {
                Some(rect) => {
                    let _ = SetWindowPos(
                        self.panel_hwnd,
                        Some(HWND_TOPMOST),
                        rect.left,
                        rect.top,
                        rect.right - rect.left,
                        rect.bottom - rect.top,
                        SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                }
                None => {
                    let _ = SetWindowPos(
                        self.panel_hwnd,
                        None,
                        0,
                        0,
                        0,
                        0,
                        SWP_HIDEWINDOW | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
            if on_screen && (self.auto_hide || self.panel.is_some()) {
                // TrackMouseEvent may report a leave immediately after showing
                // a window. Poll at 100 ms during drags or hide countdowns, and
                // relax to 200 ms when the bar or popup is stationary.
                let interval = if self.volume_drag.is_some() || self.hide_until.is_some() {
                    POINTER_CHECK_MS
                } else {
                    POINTER_IDLE_MS
                };
                SetTimer(Some(self.hwnd), POINTER_TIMER, interval, None);
            } else {
                let _ = KillTimer(Some(self.hwnd), POINTER_TIMER);
            }
            let _ = KillTimer(Some(self.hwnd), HIDE_ANIMATION_TIMER);
            if let Some(deadline) = self.hide_until {
                let wait = deadline.saturating_duration_since(Instant::now());
                SetTimer(
                    Some(self.hwnd),
                    HIDE_ANIMATION_TIMER,
                    (wait.as_millis() as u32).max(1),
                    None,
                );
            }
        }
        edge_watch::set_menu_bar((self.visible && hidden).then_some(bounds));
        self.sync_outside_click_hook()
    }

    /// The edge watcher has verified the pointer's dwell on this bar.
    pub fn input_switcher_anchor(&self, x: f32, y: f32) -> Option<POINT> {
        let bar_y = (self.visual_height - (self.bounds.bottom - self.bounds.top)).max(0) as f32;
        if y < bar_y || y >= self.visual_height as f32 {
            return None;
        }
        self.zones
            .iter()
            .find(|(left, right, action)| {
                x >= *left && x < *right && matches!(action, Action::InputLanguage)
            })
            .map(|(left, right, _)| POINT {
                x: self.bounds.left + ((left + right) * 0.5) as i32,
                y: self.bounds.top - 6,
            })
    }

    /// The icon under (`x`, `y`) and what its right-click menu offers.
    pub fn item_menu_at(&self, x: f32, y: f32) -> Option<ItemMenu> {
        let bar_y = (self.visual_height - (self.bounds.bottom - self.bounds.top)).max(0) as f32;
        if y < bar_y || y >= self.visual_height as f32 {
            return None;
        }
        let (left, right, action) = self
            .zones
            .iter()
            .find(|(left, right, _)| x >= *left && x < *right)?;
        let (key, tray) = match action {
            Action::TrayItem(idx) => {
                let item = self.look.as_ref()?.tray_items.get(*idx)?.clone();
                (item.preference_key(), Some(item))
            }
            Action::ShelfItem(idx) => {
                let look = self.look.as_ref()?;
                let path = &look.shelf.get(*idx)?.path;
                let tray = look.shelf_tray.get(*idx).cloned().flatten();
                (format!("{SHELF_KEY_PREFIX}{path}"), tray)
            }
            other => (other.preference_key()?.to_owned(), None),
        };
        Some(ItemMenu {
            key,
            tray,
            anchor: POINT {
                x: self.bounds.left + ((left + right) * 0.5) as i32,
                y: self.bounds.top - 6,
            },
            pointer: cursor_anchor(),
        })
    }

    /// Renew the host sample without rebuilding an open island or its controls.
    pub(super) fn anchor(&self, item: Action) -> Option<POINT> {
        if !self.shown() {
            return None;
        }
        let (left, right, _) = self.zones.iter().find(|(_, _, action)| *action == item)?;
        Some(POINT {
            x: self.bounds.left + ((left + right) / 2.0) as i32,
            y: self.bounds.bottom,
        })
    }

    /// Under the battery icon, for the battery's moments.
    pub fn battery_anchor(&self) -> Option<POINT> {
        self.anchor(Action::Power)
    }
}
