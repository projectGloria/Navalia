# Ultrareview Findings 01

- **Scope:** `main` → `e56aac5` (Release 0.2.5), covering commit `79b7747` (dock idle/rendering/HTTP/Settings optimizations)
- **Diff size:** 67 files changed, 4111 insertions(+), 1899 deletions(-)
- **Result:** 8 bugs, 1 nit

Most of these come from the optimization pass: a new cache, throttle or early return that skips a path that used to work.

---

## Bugs

### 1. Dropped icon pixels cause endless icon reloads
**File:** `apps/dock/src/app/assets.rs:183-194` (also `apps/dock/src/assets.rs:136`)

`drop_pixels` empties every non-group icon's BGRA buffer after upload. `prepare_assets` calls `self.icons.get(id, variant)` (line 108) *before* the `self.assets.contains_key(id)` early `continue` (line 110). `Visuals::get` treats an empty buffer as a missing icon. It removes the entry from `ready`, requests the icon again and returns `None`.

Each finished load posts `ASSETS_READY`. `assets_ready` then clears `stage` and refreshes. The refresh calls `get` again for every other icon whose pixels were dropped, so those are requested again too. When loads finish in more than one batch (for example a slow shell extraction next to fast disk-cache hits), A's completion requests B again and B's requests A, without end. The result is repeated cache reads, decodes and full scene rebuilds while the dock is idle.

**Trigger:** any stage rebuild after the first upload: a window opening, a pin change, an icon-size/theme/edge/language change, or the `assets_ready` refresh itself.

**Fix:** don't call `get` again for an icon whose GPU asset is still cached. Either skip `get` when `self.assets` already has the id, or keep a "pixels dropped" marker that `get` doesn't treat as missing.

### 2. Energy saver notifications are thrown away
**File:** `apps/dock/src/app/events.rs:526-529`

The new `hwnd != main_window()` early return on `WM_POWERBROADCAST` drops the energy saver notifications. `MAIN_WINDOW` stores the *visual* window (`lifecycle.rs:336`). `power::SaverWatch::new(input.0 as isize)` (`lifecycle.rs:269`) posts to the *input* window. On older Windows, the `RegisterPowerSettingNotification` fallback also targets that window. So `invalidate_preferences`, `power_setting_changed` and `REFRESH_TIMER` never run. The menu bar's own `_saver_watch` was removed in the same commit, so the bar doesn't get the notification either.

**Effect:** when the user turns energy saver on or off, the dock and menu bar keep the old glass/solid look until some unrelated refresh.

**Fix:** register `SaverWatch` on `main_window()`, or let the input window's power messages past the guard.

### 3. The tray `SET_PAUSED` arm can never run
**File:** `crates/navalia-shell/src/tray.rs:990-993`

`SET_PAUSED` is `WM_APP + 1` (0x8001). The earlier arm `WM_COMMAND | WM_HOTKEY | WM_USER.. if !is_taskbar_created(msg)` already matches it, because `is_taskbar_created(0x8001)` is false (registered messages are ≥ 0xC000). The pause message is therefore forwarded to Explorer's `Shell_TrayWnd` through `SendMessageTimeoutW`, which can take up to 1 s per call. The `KillTimer`/`SetTimer`, `drop_orphans` and `repost_unseen` logic never runs.

**Trigger:** every session lock and unlock (`menubar.rs:1435` `host.set_paused(locked)`).

**Fix:** move the `SET_PAUSED` arm above the `WM_USER..` arm, or exclude it in that arm's guard.

### 4. Changing the default audio device no longer restarts accessories
**File:** `crates/navalia-shell/src/status.rs:264-267`

`AudioWatch::follow_default` now calls `take_default_changed()` (`self.default_changed.swap(false, …)`), which clears the shared flag that `OnDefaultDeviceChanged` sets. Both consumers of that flag, `MenuBar::audio_changed` (`state.rs:158-166`) and `MenuBar::tick` (`state.rs:134-145`), call `volume()` first, and `volume()` calls `follow_default()`. So both of them always read the flag as false, and `restart_accessories` is skipped. The only path left is the 60 s `retry_due` fallback, and it applies only while the accessory monitor is Unavailable.

**Trigger:** the user switches the default output device (for example to a Bluetooth or USB headset) while accessories are enabled.

**Fix:** keep a single consumer of the flag. Either give `follow_default` its own private rebind flag, or have it report the change to its caller instead of clearing the flag.

### 5. Menu bar batching can get stuck on
**File:** `apps/dock/src/app/preferences.rs:391-416`

`bar.begin_batch()` sets `batch_updates = true`, but `end_batch()` runs only as the last `and_then` in the chain. If an earlier setter (`set_auto_hide`, `set_widgets`, `set_hidden_items`, `set_shelf`, `set_accessories_enabled`, `set_visible`) returns `Err`, `batch_updates` stays true for good. `defer_if_hidden()` then turns every `refresh` and `apply_look` into a no-op. The clock, status icons, tray icons and usage island stop updating until a later settings apply succeeds.

**Trigger:** in practice, `place()` failing on `SetWindowPos(...)?` or on DirectComposition `park_surface()?`/`reset_surface()?` (`apps/dock/src/menubar/layout.rs:326-375`).

**Fix:** always reset batching: call `end_batch` whatever `applied` is, or use a drop guard.

### 6. Settings shows a stale Windows animations value
**File:** `apps/settings/src-tauri/src/main.rs:76` (root cause `crates/navalia-shell/src/system.rs:323-336`)

`animations_enabled()` now caches its first answer in the process-wide `ANIMATIONS_CACHE` (`cached_bool`). Only `invalidate_preferences()` resets it, and only the dock's `WM_SETTINGCHANGE` handler calls that. The Settings process never does.

**Effect:** Settings shows the "animations are off in Windows" notice. The user turns animations back on through the linked page and returns to Settings. `refreshOnFocus` → `windows_preferences` gets the cached `false`, and the notice stays until Settings restarts.

**Fix:** have `windows_preferences` query `SystemParametersInfoW` directly (an uncached variant), or call `invalidate_preferences()` before reading.

### 7. HTTP requests no longer have an overall deadline
**File:** `crates/navalia-shell/src/http.rs:129-132`

reqwest's `.timeout(d)` capped the whole request: DNS, connect, send and the full body. The new `with_timeout(d)` only sets WinHTTP's send and receive timeouts (`WinHttpSetTimeouts`, lines 210-216), and those apply to each operation separately. Resolve and connect keep the 10 s default from `Client::new`, and nothing caps the total time or the time spent reading a body.

**Affected sites:** `crates/navalia-shell/src/http.rs:129`, `apps/dock/src/usage.rs:1411`, `apps/dock/src/usage.rs:819`, `apps/settings/src-tauri/src/updater.rs:118`, `apps/settings/src-tauri/src/wallpapers/cache.rs:69`.

**Concrete failure:** Antigravity usage is enabled while `~/.gemini/antigravity/daemon` holds stale `hub_*.json` files that point at closed ports. `fetch_antigravity` (`usage.rs:1407-1452`) tries up to 8 files × 2 schemes × 3 methods = 48 loopback POSTs. Each used to be capped at 700 ms in total (about 34 s worst case). Now connect isn't capped, and a refused loopback connect on Windows takes about 2 s, so the run can pass `WORKER_DEADLINE_MS` (60 s, `usage.rs:37`). `run_worker` then kills the child, and `fetch_in_child` substitutes `unavailable_snapshot()`. Claude and Codex results from that run are discarded, Gemini, OpenCode and Z.ai are never queried, and this repeats on every refresh.

**Fix:** make `with_timeout` a real overall deadline: cap resolve and connect at it, and check one deadline across `ReceiveResponse`/`ReadData`. Alternatively, have every caller set an explicit connect timeout and total budget.

### 8. The clock fast path never runs
**File:** `apps/dock/src/menubar/state.rs:539-547`

```rust
let mut probe = look.clock.clone();
std::mem::swap(&mut probe, &mut look.clock);
let eq = *old == look;
std::mem::swap(&mut probe, &mut look.clock);
```

`probe` starts as a clone of `look.clock`, so the swap puts the same string back and `old.clock` is never used. The outer condition guarantees `old.clock != look.clock`, so `eq` is always false. Every minute tick does a full `apply_look` rebuild, and the `ClockSlot` code never runs.

**Fix:** initialize `probe` with `old.clock.clone()`, or compare against a clone whose `clock` is set to `old.clock`.

### 9. The live-icon throttle misses icon changes
**File:** `apps/dock/src/app/assets.rs:243-248`

The new 150 ms throttle in `refresh_live_icon` acts on the first event and never checks again afterwards. `HSHELL_REDRAW` fires for both title changes and `WM_SETICON` (`events.rs:720-724`). If an app changes its title and then swaps its icon within 150 ms (for example ThrottleStop toggling red/green, a terminal updating title and badge together, or `ICON_SMALL` then `ICON_BIG` sent back-to-back), the second call returns early. The dock keeps the stale icon until another redraw arrives more than 150 ms later.

**Fix:** add a trailing check, such as a one-shot timer that runs `refresh_live_icon` again at the end of the window. Or drop the throttle, since `dynamic_window_icon_if_changed` already skips unchanged handles cheaply.

---

## Nits

### 10. `keep_shortcut` copies the shortcut id rule
**File:** `crates/navalia-shell/src/pins.rs:657-670`

`keep_shortcut` repeats line for line the id rule from `shortcut_id` (`pins.rs:348-366`): the app-id filter, `is_separate_app`, `app_exists`, the `APPS_FOLDER` format, and the `is_program` fallback. It does this only to reuse a single `read_link_details` result. A future fix to one copy (for example a new web-app launcher rule) won't reach the other, and pinned shortcuts will get an id the tracker doesn't match.

**Fix:** extract `fn id_from_details(link: &Path, details: &LinkDetails) -> Option<String>` and call it from both.
