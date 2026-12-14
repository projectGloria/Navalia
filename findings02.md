# Ultrareview Findings 02

- **Scope:** `main` → `e56aac5` (Release 0.2.5), covering commit `79b7747` (dock idle/rendering/HTTP/Settings optimizations)
- **Diff size:** 67 files changed, 4111 insertions(+), 1899 deletions(-)
- **Result:** 10 bugs, all normal severity

Like run 01, most of these come from the optimization pass: a new cache, throttle, flag or early return skips a path that used to work. Finding 8 (an auto-hidden menu bar that becomes unreachable) is new in this run. The `keep_shortcut` nit from run 01 was not reported again.

---

## Bugs

### 1. Dropped icon pixels cause an icon reload loop
**File:** `apps/dock/src/app/assets.rs:183-193` (also `apps/dock/src/assets.rs:130-136`)

`drop_pixels` empties each icon's pixel buffer after upload, and `Visuals::get` now reloads any entry whose buffer is empty. `prepare_assets` calls `self.icons.get(id, variant)` (line 108) *before* the `self.assets.contains_key(id)` early `continue` (line 110). As a result, every scene rebuild discards and re-requests every icon whose pixels were dropped, even when its GPU brush is still cached.

**Trigger:** startup, or any `StageKey` change (a window opening or closing), when icon results reach the UI in more than one `ASSETS_DELAY_MS` (16 ms) batch. This is likely on a cold `IconCache`: the FNV rename invalidates every old cache entry on upgrade, and slow shell extractions cause it too.

**Effect:** batch B1 arrives. `assets_ready` sets `stage = None` and rebuilds, and `prepare_assets` drops B1's pixels. Then B2 arrives, and the rebuild re-requests B1. When B1's reload arrives, the rebuild re-requests B2, and this repeats without end. The icon workers keep decoding 256 px icons and the UI thread rebuilds the whole dock every few tens of ms, so the dock never goes idle. Even without the split, every window open or close now reloads every dock icon and causes a second full rebuild.

**Fix:** call `get` only after the `contains_key` check, and keep a "pixels dropped" marker that `get` treats as loaded. Reload only when `assets` was actually cleared.

### 2. Changing the default audio device no longer restarts accessories
**File:** `crates/navalia-shell/src/status.rs:265-267` (readers: `apps/dock/src/menubar/state.rs:139`, `:162`)

`follow_default()` now consumes the shared `default_changed` flag through `take_default_changed()`, which calls `swap(false)` (`status.rs:205-206`). Both menu-bar readers call `AudioWatch::volume()` first, and `volume()` calls `follow_default()`. Their own `take_default_changed()` then always returns `false`.

**Trigger:** the user switches the default output device, or plugs one in (for example a Bluetooth headset), while the accessory battery indicator is on.

**Effect:** `restart_accessories` never runs, so the new headset's battery never appears in the bar. The 60 s retry runs only while the monitor is Unavailable, so a reader that is already Ready never picks up the new device.

**Fix:** have `follow_default` read the flag without clearing it (`load`), or give it its own private flag.

### 3. Energy Saver notifications are thrown away
**File:** `apps/dock/src/app/events.rs:526-529`

The new `if hwnd != main_window() { return }` guard on `WM_POWERBROADCAST` drops `PBT_POWERSETTINGCHANGE`. Both windows share one `wndproc` (`lifecycle.rs:194`). `MAIN_WINDOW` stores the *visual* window (`lifecycle.rs:336`), but `power::SaverWatch::new(input.0 as isize)` (`lifecycle.rs:269`) is registered on the *input* window. The same commit also removed the menu bar's own `SaverWatch`, so nothing records the Energy Saver state any more.

**Effect:** when the user turns Energy Saver on or off by hand, the dock and menu bar keep the old glass/solid look until some unrelated refresh.

**Fix:** register `SaverWatch` on `main_window()`, or let `PBT_POWERSETTINGCHANGE` through from the window it is registered on.

### 4. The tray `SET_PAUSED` arm can never run
**File:** `crates/navalia-shell/src/tray.rs:990-993`

`SET_PAUSED` is `WM_APP + 1` (0x8001, `tray.rs:95`). The earlier arm `WM_COMMAND | WM_HOTKEY | WM_USER.. if !is_taskbar_created(msg)` already matches every message ≥ `WM_USER`, so the pause message is forwarded to Explorer's `Shell_TrayWnd` with `SendMessageTimeoutW`.

**Trigger:** every session lock and unlock (`MenuBar::set_session_locked` → `TrayHost::set_paused`).

**Effect:** `HOST_TIMER` is never killed during lock, so the CPU saving while locked doesn't happen. On unlock, the immediate `keep_in_front`/`drop_orphans`/`repost_unseen` pass doesn't run either, so orphaned icons and z-order are only fixed at the next 5 s tick.

**Fix:** move the `SET_PAUSED` arm above the `WM_USER..` arm, or exclude it in that arm's guard.

### 5. The clock fast path never runs
**File:** `apps/dock/src/menubar/state.rs:539-547`

`let mut probe = look.clock.clone();` (line 541) clones the *new* clock, so swapping it with `look.clock` changes nothing. `*old == look` (line 543) then compares the old look against a look that still holds the new clock. It is always false, because `old.clock != look.clock` was just checked.

**Effect:** every minute tick falls through to the full look rebuild instead of re-texturing only the clock visual. The per-minute allocation and redraw saving never happens.

**Fix:** initialize `probe` from `old.clock`: swap the old clock into `look` for the comparison, then swap it back.

### 6. HTTP requests no longer have an overall deadline
**File:** `apps/dock/src/usage.rs:1407-1411` (also `usage.rs:819`, root cause `crates/navalia-shell/src/http.rs:129-131`, `:210-216`)

reqwest's `.timeout()` was a total per-request deadline. Its replacement, `with_timeout()`, only sets `request_timeout_ms`. `Client::new` leaves `connect_timeout_ms` at 10 000 (`http.rs:102`), and `WinHttpSetTimeouts` uses it for resolve and connect. Send and receive get `request_timeout_ms` each, per operation. So neither the 700 ms Antigravity cap nor the 6 s per-request cap bounds a request any more.

**Concrete failure:** the Antigravity daemon directory holds stale `hub_*.json` files whose ports are closed. `fetch_antigravity` can try up to 8 files × 2 schemes × 3 methods = 48 loopback POSTs. A refused connect to 127.0.0.1 on Windows takes about 2 s because SYNs are retried, which reqwest used to cut off at 700 ms. That adds up to about 96 s, so the `--usage-worker` passes the 60 s `WORKER_DEADLINE_MS` and is killed. Every provider then shows unavailable, including Claude and Codex results that had already succeeded. Before, the worst case was about 34 s. Remote providers lose their 6 s cap too: one request can now take 10 s resolve + 10 s connect + 6 s send + 6 s per receive read.

**Fix:** make `with_timeout` also cap the resolve and connect timeouts, or have the callers set `with_connect_timeout`.

### 7. Menu bar batching can get stuck on
**File:** `apps/dock/src/app/preferences.rs:390-415`

`begin_batch()` sets `batch_updates = true` (`menubar.rs:1407-1408`). The only reset is in `end_batch()` (`menubar.rs:1412-1413`), which runs only as the last `.and_then` link (`preferences.rs:415`). If an earlier setter (`set_widgets`, `set_hidden_items`, `set_shelf`, `set_accessories_enabled`, `set_visible`) returns `Err`, `batch_updates` stays `true`.

**Trigger:** any setter in the chain failing during `apply_menu_bar_setting`. This is an uncommon Win32 or composition failure, such as `SetWindowPos` or a composition call after a device reset.

**Effect:** `defer_if_hidden()` short-circuits every later `refresh()` and `apply_look()`. The clock, status icons and AI usage stop updating until the user changes a setting again and the whole chain succeeds.

**Fix:** call `end_batch` (or reset `batch_updates`) whether the chain succeeds or fails, for example with a drop guard or by calling it outside the `and_then` chain.

### 8. An auto-hidden menu bar can become unreachable after a display change
**File:** `apps/dock/src/menubar/state.rs:261-279`

`defer_if_hidden()` skips `refresh`/`apply_look` while an auto-hidden bar is not shown, and `set_defer_hidden_builds(true)` is always on. The draw path is the only code that recomputes `self.bounds` from the primary monitor (`draw.rs:1011`). `place()` keeps calling `edge_watch::set_menu_bar(Some(stale bounds))` (`layout.rs:401`).

**Trigger:** menu-bar auto-hide is on, the bar is hidden, and the primary display's geometry changes (resolution, DPI, or docking/undocking a laptop). `WM_DISPLAYCHANGE`/`WM_DPICHANGED` → `REFRESH_TIMER` → `app.refresh()` → `bar.refresh()` (`events.rs:504-517`, `:646-650`) only sets `dirty`.

**Effect:** `Edges::at` reveals the bar only when the pointer is in the last 2 px of the stale rect. If the new screen is shorter or shifted (for example the bottom was 1080 and is now 900), that rect can't be reached. `flush_if_dirty` requires `shown()`, `tick()` defers again, and the Settings path (`end_batch`/`flush_if_dirty`) also requires `shown()`. The bar can't be revealed until Navalia restarts.

**Fix:** when the screen or scale changes, always recompute the bounds and call `place()` (which updates `edge_watch`), even while the visual rebuild is deferred.

### 9. Settings shows a stale Windows animations value
**File:** `crates/navalia-shell/src/system.rs:323-336` (also `apps/settings/src-tauri/src/main.rs:76`)

`animations_enabled()` now uses `cached_bool(&ANIMATIONS_CACHE, ...)`, a process-wide cache that only `invalidate_preferences()` clears. Only the dock's wndproc calls that, on `WM_SETTINGCHANGE`. The Settings process never clears its cache.

**Effect:** in Settings the user clicks "open animation settings", turns Windows "Animation effects" on or off, and comes back. `refreshOnFocus` → `loadWindowsPreferences` → `windows_preferences` returns the cached value, so the animations notice stays wrong until Settings restarts.

**Fix:** have Settings use an uncached query, or call `invalidate_preferences()` before reading.

### 10. The live-icon throttle misses icon changes
**File:** `apps/dock/src/app/assets.rs:243-249`

`refresh_live_icon` ignores any `HSHELL_REDRAW` that arrives within 150 ms of the previous one for the same window (`live_icon_checked`), and nothing checks again later. `HSHELL_REDRAW` fires for both title and icon changes (`events.rs:723`). The first redraw is checked while the old icon is still set, and it stamps `live_icon_checked`. A second redraw carrying the new icon then returns early. `sync()` only re-reads icons for newly listed windows (`activation.rs:565`).

**Trigger:** a window sends two `HSHELL_REDRAW`s less than 150 ms apart and then goes quiet. A typical case is `SetWindowText` followed by `WM_SETICON` (for example ThrottleStop, or a terminal that retitles just before swapping its icon).

**Effect:** the dock keeps showing the stale icon.

**Fix:** when a call is throttled, arm a one-shot timer (or set a pending flag) so the check runs again when the 150 ms window ends.
