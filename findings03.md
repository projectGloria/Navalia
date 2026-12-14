# Navalia review at 920aa98

## Follow-up on the working tree

The original findings below describe the baseline. The working tree now includes these corrections.

* Task Manager primary activation uses the dock's existing shell launch command for both native and Explorer entries. A live regression started with another window in front, called the revised handler with the real tray icon and verified that the original Task Manager PID became foreground. The check passed twice. Physical pointer injection into the dock and minimized-to-tray restoration were not tested.
* The custom hidden-icons menu collects both presses for native callbacks using the Windows double-click interval. This delays ordinary single clicks for those rows. Task Manager and Explorer-only rows use immediate default activation. UI Automation only supplies a default action and a context menu.
* GUID identity is preserved in both the shell and menu bar. Native callbacks reject a changed owner PID. Tooltip-only refreshes keep the rendered click targets current. Explorer lookups hold COM through invocation, reject ambiguous names, retry a missing button once, and report failures. Shelf shortcuts can launch on a missing target.
* Settings takes its initial state and update preference from the first accepted snapshot. A delayed startup response can no longer undo a focus refresh or local edit. All three manifests agree at 0.3.2.
* All seven original native failures now pass. The fixtures check timer absence, bottom-edge dwell, focus transfer during minimization, shared bottom-edge space, measured popup overflow, slider movement with its sound icon, running-only provider filtering and the two accessory context-menu zones.

### Verification after fixes

439 standard Rust test executions, 34 Settings tests and 66 normally ignored native test executions passed across the final runs. Rust counts include modules shared with spike binaries and exclude nested helper runs. The native total comprises 63 serial workspace checks, one Task Manager check and two taskband checks with the installed dock temporarily stopped. Two spike menu tests failed during a concurrent desktop focus change and passed both in isolation and on the uninterrupted rerun. Run those fixtures without interacting with the desktop.

Settings production build, dock debug build, formatting, workspace Clippy with warnings denied and diff whitespace checks passed. The installed dock was restarted unchanged. No release or installation was performed.

## Original assessment

Review only. Source inspection focused on tray input, Explorer integration, Settings state and persistence, and update handling. Automated checks covered the workspace. This is a risk-based review, with no exhaustive manual pass over hardware, display configurations, installers or release automation.

## Task Manager triage

The live pass below supersedes the initial static assessment. The local log contains two generic hidden-icon failures with no target identity.

### Windows session results

On this machine, a temporary Rust integration test used the running Task Manager PID to select its visible icon from TrayHost. It queried the foreground window's PID before and after dispatch. The installed dock stayed running. The desktop automation tool reported higher Windows integrity for Task Manager and did not expose the dock as an input target. These are direct API observations. A physical click can confer foreground rights the test worker lacks.

* In two runs the icon reported callback 1125 and version 0. Both Left and Double returned Sent. Task Manager remained in the background at each 180 ms check and after another second. The Blocked fallback therefore did not run automatically.
* In a separate fallback check the native CPU/Memory/Disk/Network tooltip failed Explorer lookup. Explorer prefixed the readings with “Task Manager”. Calling overflow::invoke with the freshly enumerated Explorer name returned true, with Task Manager still in the background a second later. Reusing that name then returned false. The CPU value changed from 24% to 13% during this run. A fresh lookup alone does not guarantee restoration.
* Prioritize a stable Task Manager identity and test an explicit activation path from a real user gesture. Check foreground and minimized state separately. Preserve context menus. No blanket double-click conversion.
* Installed Settings v0.3.2 opened, rendered all six sections and closed. Preferences were left unchanged.

### Normally ignored Windows tests

63 workspace test executions, 56 passed and 7 failed. Counts include repeated modules built into spike binaries. All seven failures repeated in separate processes. The stalled USB and frozen-process helpers ran through their parent tests. The two tests that redirect the live TaskbandHWND property were excluded because the installed dock owns it and cleanup resets it to Explorer.

| Failing check under apps/dock/src | Observation and interpretation |
| --- | --- |
| app/visibility/tests.rs:350 | The second KillTimer failed. visibility.rs:406 already removes an idle timer. Verify absence of subsequent callbacks instead of requiring another successful removal. |
| edge_watch.rs:436 | No notification within two seconds. The fixture places the pointer at the top of a 30 px rectangle. The bar now watches its bottom edge at line 81. |
| flight.rs:1256 | The test expects minimization to cancel on focus change. Lines 1034–1036 explicitly allow focus transfer during minimization. Test restoration separately. |
| menubar/tests.rs:268 | Expected a reserved strip. menubar.rs:1585 always returns None for the bottom bar. |
| menubar/tests.rs:475 | A scrolling viewport exists at 100% scale. Check measured content against available height before assuming it fits. |
| menubar/tests.rs:907 | With OpenCode data absent, the combined assertion for no hit targets and no panel failed. Separate the assertions and isolate unrelated widgets. |
| menubar/tests.rs:1068 | Nine hit zones instead of seven after adding accessories. Inspect which actions own the extra two zones before changing the expected count. |

Passed coverage included native window activation, grouping, menu previews, desktop composition, power callbacks, Bluetooth observation, USB discovery, worker timeouts, test-owned process termination, temporary scheduled task creation/removal, wallpaper cache download and tray collection. The collector test itself has no minimum icon assertion. The temporary PID probe independently verified a visible Task Manager icon.

Still unverified are physical tray clicks and right-click menus, minimized-to-tray restoration, actual hardware hot-plug, other Windows builds and display arrangements, and takeover/recovery with the installed dock stopped. No user processes were force-terminated.

1. **High — The hidden-icons list cannot send a native double-click.** In `apps/dock/src/app/tray_menus.rs:415-457` a normal selection always sends Left. Only the pinned bar tracks consecutive clicks in `apps/dock/src/menubar/input.rs:767-785`. The event builder in `crates/navalia-shell/src/tray.rs:449-461` emits WM_LBUTTONDBLCLK only for Double. Owners that restore only on that event cannot be restored by this list path. Add explicit activation handling and test a fixture owner that ignores single clicks. Preserve single-click toggles for other owners.

2. **High — Explorer fallback loses the gesture and hides failures.** In `apps/dock/src/app/tray_menus.rs:226-264` both Explorer-owned icons and blocked callbacks pass only a right-button flag. Left and Double both become UI Automation Invoke. The caller returns true before the worker resolves the button. If lookup fails, the shelf never takes its launch fallback at `menubar/input.rs:746-759`. Return a completion result to the UI thread. Distinguish missing button, access denied and invocation failure. Retry a fresh lookup once on a missing button. Avoid blindly launching after a successful dispatch.

3. **High — Distinct GUID icons can replace or delete one another.** In `crates/navalia-shell/src/tray.rs:309-333` a missing GUID match falls back to owner and numeric ID even when the stored icon has a different GUID. Add A and B with the same window and ID zero but distinct GUIDs. B overwrites A. Deleting A can then remove B. Restrict migration to an unambiguous window-keyed record. Assert both survive the adds and only B survives deletion of A.

4. **Medium — Dynamic tooltip fallback outlives COM initialization.** In `crates/navalia-shell/src/overflow.rs:190-230` the prefix candidate escapes with_buttons. Its COM guard drops before action runs on the saved element. On a fresh worker the invocation and release can occur after uninitialization. Keep the apartment alive through selection, invocation and release. Test on a fresh worker with a tooltip changing between enumeration and click.

5. **Medium — Tooltip collisions can activate the wrong app.** In `overflow.rs:120-164,190-213,337-370` identical names collapse and the first prefix candidate wins when exact lookup fails. Two accounts named “Mail - A” and “Mail - B” can route a stale “Mail - C” click to A. Retain per-button identity where available and reject ambiguous matches. Test with reversed enumeration order.

6. **Medium — A stale owner handle can receive a click after reuse.** In `tray.rs:540-555` the code reads the current PID but never compares it with the captured owner_pid before dispatch. Close the original owner between list display and selection and simulate a different PID at the same handle. Reject the stale selection and refresh the list.

## Settings and release metadata

7. **Medium — Initial Settings load can overwrite a newer view.** In `apps/settings/src/App.tsx:132-160` focus reads check request order and pending edits. The initial read checks only alive. Delay that read, let a focus read populate controls, edit one, then resolve the initial snapshot. The control reverts while the queued write retains the edit. Use a shared read generation and keep update initialization independent. Test both completion orders.

8. **Low — Version drift.** `Cargo.toml:6` and `gloria.toml:3` say 0.3.2 while `apps/settings/package.json:4` says 0.3.1. Validate all three in release preparation. No version files changed during review.

## Verification

Settings tests passed (33), as did the frontend build, Rust formatting, workspace Clippy with warnings denied and locked workspace tests. The default pnpm shim pointed at a missing executable, so the fallback pnpm was used. Rust includes ignored tests. Passing checks do not establish end-to-end tray activation.

The two earlier reports cover older code. For example, SET_PAUSED is now excluded from generic forwarding, batch cleanup runs separately, HTTP has a deadline and Settings queries animation preferences directly. Those historical findings are excluded here.

For the reported case, record the icon source, gesture, callback version, dispatch result and Explorer match count without recording tooltip contents. Compare pinned bar, hidden list and Explorer with single, double and right clicks, then repeat after Task Manager's tooltip changes. Check whether the existing window becomes visible and foreground, not just whether dispatch succeeded.
