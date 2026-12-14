import { getVersion } from "@tauri-apps/api/app";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { useCallback, useEffect, useRef, useState } from "react";
import {
  type AiProvider,
  type AiUsagePosition,
  type Appearance,
  type Config,
  type DockPosition,
  type DockDensity,
  type DockAutoHideSpeed,
  type TaskbarStyle,
  type GenieSpeed,
  type MascotCharacter,
  type IslandStyle,
  type Language,
  type UpdateInfo,
  type WindowsPreferences,
  AI_USAGE_INTERVAL,
  ICON_SIZE,
  MAX_MAGNIFIED_SIZE,
  checkUpdate,
  defaultConfig,
  getAutostart,
  openAnimationSettings,
  loadWindowsPreferences,
  installUpdate,
  loadConfig,
  loadWallpaperPreview,
  openReleaseNotes,
  openRepository,
  pickClockTarget,
  pickShelfItem,
  pickFolder,
  saveConfig,
  setAutostart,
} from "./config";
import { Card, Row, Segmented, Select, Slider, SubRow, Toggle, VisualChoices } from "./controls";
import { DockDensityPreview, DockPreview, IslandPreview, MascotPreview, SettingIcon, SpeedPreview, ThemePreview } from "./visuals";
import { type SectionId, SectionIcon } from "./icons";
import { UpdateBanner } from "./UpdateBanner";
import { WallpaperGallery } from "./WallpaperGallery";
import { type Texts, LANGUAGE_OPTIONS, isTextsLoaded, loadTexts, resolveLanguage, textsFor } from "./i18n";

type UpdateState =
  | { kind: "off" }
  | { kind: "checking" }
  | { kind: "current" }
  | { kind: "available"; info: UpdateInfo }
  | { kind: "installing"; info: UpdateInfo; progress: number | null }
  | { kind: "installFailed"; info: UpdateInfo }
  | { kind: "error" };

const toUpdateState = (found: UpdateInfo | null): UpdateState =>
  found ? { kind: "available", info: found } : { kind: "current" };

/** An update is waiting for the user: the banner and the badge show. */
const pendingUpdate = (state: UpdateState): UpdateInfo | null =>
  state.kind === "available" || state.kind === "installing" || state.kind === "installFailed"
    ? state.info
    : null;

interface ProgressEvent {
  downloaded: number;
  total: number | null;
}

/** Dragging a slider saves at most this often; discrete clicks save quickly. */
const SAVE_DELAY_MS = 60;
const SLIDER_SAVE_DELAY_MS = 150;
/** How long the reset button stays armed after the first click. */
const RESET_CONFIRM_MS = 4000;

export function App() {
  const [config, setConfig] = useState<Config | null>(null);
  const [autostart, setAutostartState] = useState(false);
  const [windowsPreferences, setWindowsPreferences] = useState<WindowsPreferences | null>(null);
  // Keep the animation notice from flashing while the initial system read is pending.
  const animations = windowsPreferences?.animations ?? true;
  const [section, setSection] = useState<SectionId>("dock");
  const [failed, setFailed] = useState(false);
  const [version, setVersion] = useState("");
  const [updateState, setUpdateState] = useState<UpdateState>({ kind: "checking" });
  const [confirmingReset, setConfirmingReset] = useState(false);
  const [projectError, setProjectError] = useState(false);
  const [wallpaper, setWallpaper] = useState<string | null>(null);
  useEffect(() => {
    let alive = true;
    loadWallpaperPreview().then((image) => { if (alive) setWallpaper((current) => current ?? image); });
    return () => { alive = false; };
  }, []);
  /** "Later" hides the banner until Settings is opened again. */
  const [bannerDismissed, setBannerDismissed] = useState(false);
  const [, setLocaleTick] = useState(0);
  const pending = useRef<Partial<Config> | null>(null);
  const writes = useRef(Promise.resolve(true));
  const timer = useRef<number | undefined>(undefined);
  const resetTimer = useRef<number | undefined>(undefined);
  const sliderDragging = useRef(false);

  const flushSettings = useCallback(() => {
    window.clearTimeout(timer.current);
    if (pending.current) {
      writes.current = writes.current.then(async () => {
        // Take the patch when its turn starts. A failed earlier write can then
        // rejoin the queue without overwriting a newer choice for the same key.
        const latest = pending.current;
        if (!latest) return true;
        pending.current = null;
        try {
          await saveConfig(latest);
          setFailed(false);
          return true;
        } catch {
          pending.current = Object.assign({}, latest, pending.current);
          setFailed(true);
          return false;
        }
      });
    }
    return writes.current;
  }, []);

  useEffect(() => {
    let alive = true;
    let focusRead = 0;
    const readWindowsPreferences = () => {
      loadWindowsPreferences()
        .then((values) => { if (alive) setWindowsPreferences(values); })
        .catch(() => { });
    };
    let initialized = false;
    const initializeUpdates = (loaded: Config) => {
      if (initialized) return;
      initialized = true;
      if (!loaded.checkUpdates) {
        setUpdateState({ kind: "off" });
        return;
      }
      checkUpdate()
        .then((found) => alive && setUpdateState(toUpdateState(found)))
        .catch(() => alive && setUpdateState({ kind: "error" }));
    };
    const refreshOnFocus = async () => {
      const read = ++focusRead;
      readWindowsPreferences();
      const queued = flushSettings();
      if (!await queued || !alive || pending.current || writes.current !== queued) return;
      const loaded = await loadConfig();
      // A dock menu may have hidden an item. Never replace a newer local edit
      // or a newer focus read with an older snapshot from the native bridge.
      if (alive && read === focusRead && !pending.current && writes.current === queued) {
        setConfig(loaded);
        initializeUpdates(loaded);
      }
    };
    const onFocus = () => { void refreshOnFocus().catch(() => { }); };
    readWindowsPreferences();
    window.addEventListener("focus", onFocus);
    loadConfig()
      .then((loaded) => {
        // A focus read may already have populated the controls and allowed edits.
        if (!alive || initialized) return;
        setConfig(loaded);
        initializeUpdates(loaded);
      })
      .catch(() => alive && !initialized && setFailed(true));
    // Autostart queries Task Scheduler/registry off the config critical path so first paint isn't delayed.
    getAutostart()
      .then((starts) => alive && setAutostartState(starts))
      .catch(() => { });
    getVersion()
      .then((current) => alive && setVersion(current))
      .catch(() => { });
    const progress = listen<ProgressEvent>("update-progress", ({ payload }) => {
      const share = payload.total ? Math.min(payload.downloaded / payload.total, 1) : null;
      setUpdateState((state) => (state.kind === "installing" ? { ...state, progress: share } : state));
    });
    let closing = false;
    // The first close after a failed save stays open to show the error; a
    // second one closes anyway, so a write that keeps failing (a read-only
    // folder, a full disk) can never trap the window.
    let warned = false;
    const close = getCurrentWindow().onCloseRequested(async (event) => {
      if (!alive || closing) {
        event.preventDefault();
        return;
      }
      closing = true;
      // A change can be buffered or queued while an earlier write finishes.
      let drained: Promise<boolean>;
      do {
        drained = flushSettings();
        if (!await drained) {
          closing = false;
          if (warned) return;
          warned = true;
          event.preventDefault();
          return;
        }
      } while (pending.current || writes.current !== drained);
    });
    return () => {
      alive = false;
      window.removeEventListener("focus", onFocus);
      window.clearTimeout(timer.current);
      window.clearTimeout(resetTimer.current);
      progress.then((unlisten) => unlisten()).catch(() => { });
      close.then((unlisten) => unlisten()).catch(() => { });
    };
  }, [flushSettings]);

  // Shows the change at once and saves the latest value shortly after, so a
  // slider drag does not write the file on every pixel.
  const update = useCallback((patch: Partial<Config>) => {
    setConfig((current) => {
      if (!current) return current;
      const next = { ...current, ...patch };
      if (next.magnifiedSize < next.iconSize) next.magnifiedSize = next.iconSize;
      return next;
    });
    pending.current = { ...pending.current, ...patch };
    window.clearTimeout(timer.current);
    const delay = sliderDragging.current ? SLIDER_SAVE_DELAY_MS : SAVE_DELAY_MS;
    timer.current = window.setTimeout(() => void flushSettings(), delay);
  }, [flushSettings]);

  const startSliderDrag = useCallback(() => {
    sliderDragging.current = true;
  }, []);

  const commitSlider = useCallback(() => {
    sliderDragging.current = false;
    void flushSettings();
  }, [flushSettings]);

  const changeAutostart = useCallback((enabled: boolean) => {
    setAutostartState(enabled);
    setAutostart(enabled).catch(() => {
      setAutostartState(!enabled);
      setFailed(true);
    });
  }, []);

  const recheck = useCallback(() => {
    setUpdateState({ kind: "checking" });
    checkUpdate(true)
      .then((found) => setUpdateState(toUpdateState(found)))
      .catch(() => setUpdateState({ kind: "error" }));
  }, []);

  const install = useCallback((info: UpdateInfo) => {
    setUpdateState({ kind: "installing", info, progress: null });
    // On success the installer replaces this app and this process exits.
    installUpdate().catch(() => setUpdateState({ kind: "installFailed", info }));
  }, []);

  const showNotes = useCallback((info: UpdateInfo) => {
    if (info.notes) openReleaseNotes(info.notes).catch(() => { });
  }, []);

  const showProject = useCallback(() => {
    openRepository().then(() => setProjectError(false)).catch(() => setProjectError(true));
  }, []);

  // Two clicks: the first arms the button, the second resets. Pinned and
  // recent apps stay; they belong to the user, not to the settings.
  const reset = useCallback(() => {
    if (!confirmingReset) {
      setConfirmingReset(true);
      resetTimer.current = window.setTimeout(() => setConfirmingReset(false), RESET_CONFIRM_MS);
      return;
    }
    window.clearTimeout(resetTimer.current);
    setConfirmingReset(false);
    defaultConfig()
      .then(({ pinned: _pinned, recent: _recent, shortcutsFolder: _folder, ...defaults }) =>
        update(defaults),
      )
      .catch(() => setFailed(true));
  }, [confirmingReset, update]);

  const appearance = config?.appearance ?? "auto";
  useEffect(() => {
    getCurrentWindow().setTheme(windowTheme(appearance)).catch(() => { });
  }, [appearance]);

  const activeLanguage = config
    ? resolveLanguage(config.language, config.language === "auto" ? navigator.language : "")
    : "en";
  useEffect(() => {
    if (isTextsLoaded(activeLanguage)) return;
    let alive = true;
    void loadTexts(activeLanguage).then(() => {
      if (alive) setLocaleTick((tick) => tick + 1);
    });
    return () => { alive = false; };
  }, [activeLanguage]);

  const localeTag = config?.language === "auto" || !config ? navigator.language : config.language;
  const durationFormatRef = useRef<{ locale: string; fmt: Intl.NumberFormat } | null>(null);
  if (durationFormatRef.current?.locale !== localeTag) {
    durationFormatRef.current = { locale: localeTag, fmt: new Intl.NumberFormat(localeTag) };
  }
  const durationFormat = durationFormatRef.current.fmt;
  const appWindowRef = useRef<ReturnType<typeof getCurrentWindow> | null>(null);
  if (!appWindowRef.current) {
    appWindowRef.current = getCurrentWindow();
  }
  const appWindow = appWindowRef.current;

  if (!config) return <div className="window" />;
  const language = activeLanguage;
  const t = textsFor(language);
  const chooseFolder = () => {
    pickFolder(config.shortcutsFolder)
      .then((folder) => folder && update({ shortcutsFolder: folder }))
      .catch(() => setFailed(true));
  };
  const chooseClockTarget = () => {
    pickClockTarget(config.menuBarClockTarget ?? null, t.clockTargetApps, t.clockTargetAllFiles)
      .then((target) => target && update({ menuBarClockTarget: target }))
      .catch(() => setFailed(true));
  };
  const shelf = config.menuBarShelf ?? [];
  const addToShelf = (folder: boolean) => {
    pickShelfItem(folder, t.clockTargetApps, t.clockTargetAllFiles)
      .then((path) => {
        if (path && !shelf.some((item) => item.toLowerCase() === path.toLowerCase())) {
          update({ menuBarShelf: [...shelf, path] });
        }
      })
      .catch(() => setFailed(true));
  };
  const moveShelfItem = (index: number, by: number) => {
    const next = [...shelf];
    const [item] = next.splice(index, 1);
    next.splice(index + by, 0, item);
    update({ menuBarShelf: next });
  };
  const menuShortcuts = config.menuShortcuts ?? [];
  const addMenuShortcut = () => {
    pickShelfItem(false, t.clockTargetApps, t.clockTargetAllFiles)
      .then((path) => {
        if (path && !menuShortcuts.some((item) => item.toLowerCase() === path.toLowerCase())) {
          update({ menuShortcuts: [...menuShortcuts, path] });
        }
      })
      .catch(() => setFailed(true));
  };
  const moveMenuShortcut = (index: number, by: number) => {
    const next = [...menuShortcuts];
    const [item] = next.splice(index, 1);
    next.splice(index + by, 0, item);
    update({ menuShortcuts: next });
  };
  const ownMenuBarTheme = config.menuBarAppearance != null;
  const autoHideOn = config.autoHide || (config.smartHide ?? false);
  const taskbarStyle: TaskbarStyle = config.taskbarStyle ?? "clear";
  const themeChoices = section === "appearance" ? THEMES.map((theme) => ({
    value: theme,
    label: themeName(t, theme),
    detail: theme === "auto" || theme === "frosted" || theme === "liquidGlass" ? t.themeAutoDetail : undefined,
    preview: <ThemePreview appearance={theme} wallpaper={wallpaper} />,
  })) : [];
  const waiting = pendingUpdate(updateState);
  // An update the user asked for keeps its banner even after "Later".
  const showBanner =
    waiting !== null && (!bannerDismissed || updateState.kind !== "available");

  return (
    <div className="window" lang={language} dir={language === "ar" ? "rtl" : "ltr"}>
      <aside className="sidebar" data-tauri-drag-region>
        <div className="traffic">
          <button
            type="button"
            className="light light-close"
            aria-label={t.close}
            onClick={() => appWindow.close()}
          >
            <svg viewBox="0 0 12 12" className="light-icon" aria-hidden="true">
              <path
                d="M 3.5 3.5 L 8.5 8.5 M 8.5 3.5 L 3.5 8.5"
                stroke="#4c0002"
                strokeWidth="1.2"
                strokeLinecap="round"
              />
            </svg>
          </button>
          <button
            type="button"
            className="light light-minimize"
            aria-label={t.minimize}
            onClick={() => appWindow.minimize()}
          >
            <svg viewBox="0 0 12 12" className="light-icon" aria-hidden="true">
              <path
                d="M 2.5 6 L 9.5 6"
                stroke="#995700"
                strokeWidth="1.3"
                strokeLinecap="round"
              />
            </svg>
          </button>
          <button
            type="button"
            className="light light-zoom"
            aria-label={t.zoom}
            onClick={() => appWindow.toggleMaximize()}
          >
            <svg viewBox="0 0 12 12" className="light-icon" aria-hidden="true">
              <path
                d="M 9.5 2.5 L 9.5 6.5 L 5.5 2.5 Z M 2.5 9.5 L 2.5 5.5 L 6.5 9.5 Z"
                fill="#006500"
              />
            </svg>
          </button>
        </div>
        <nav>
          {SECTIONS.map((id) => (
            <NavItem
              key={id}
              section={id}
              active={section === id}
              onSelect={() => setSection(id)}
              badge={id === "system" && waiting ? t.updateBadge : undefined}
            >
              {sectionTitle(t, id)}
            </NavItem>
          ))}
        </nav>
        <footer className="sidebar-footer">
          <button type="button" className="project-link" onClick={showProject}>
            <SettingIcon name="star" size={20} />
            <span><strong>{t.githubTitle}</strong><span>{t.githubStar}</span></span>
            <SettingIcon name="external" size={12} />
          </button>
          {projectError ? <p className="project-error" role="alert">{t.githubError}</p> : null}
          <div className="sidebar-version"><span>Navalia</span><span>{version ? `v${version}` : ""}</span></div>
        </footer>
      </aside>

      <main className="content">
        <header className="content-title" data-tauri-drag-region>
          {sectionTitle(t, section)}
        </header>
        {showBanner && waiting ? (
          <UpdateBanner
            t={t}
            info={waiting}
            progress={updateState.kind === "installing" ? updateState.progress : null}
            installing={updateState.kind === "installing"}
            failed={updateState.kind === "installFailed"}
            onInstall={() => install(waiting)}
            onLater={() => setBannerDismissed(true)}
            onNotes={() => showNotes(waiting)}
          />
        ) : null}
        <div className="content-body" key={section}>
          {section === "appearance" ? (
            <>
              <Card>
                <VisualChoices<Appearance>
                  label={ownMenuBarTheme ? t.themeDock : t.theme}
                  columns={3}
                  value={config.appearance ?? "auto"}
                  options={themeChoices}
                  onChange={(appearance) => update({ appearance })}
                />
                <p className="card-note row-hint">{ownMenuBarTheme ? t.themeDockHint : t.themeHint}</p>
                <Row icon={<SettingIcon name="menu" />} label={t.menuBarThemeSame} hint={t.menuBarThemeSameHint}>
                  <Toggle
                    label={t.menuBarThemeSame}
                    checked={!ownMenuBarTheme}
                    // Turning it off starts from the dock's theme, so nothing
                    // changes on screen until another theme is chosen.
                    onChange={(same) => update({ menuBarAppearance: same ? null : config.appearance ?? "auto" })}
                  />
                </Row>
                <SubRow label={t.menuBarTheme} stacked open={ownMenuBarTheme}>
                  <VisualChoices<Appearance>
                    label={t.menuBarTheme}
                    hideLabel
                    columns={3}
                    value={config.menuBarAppearance ?? config.appearance ?? "auto"}
                    options={themeChoices}
                    onChange={(menuBarAppearance) => update({ menuBarAppearance })}
                  />
                </SubRow>
              </Card>
              <WallpaperGallery texts={t} onApplied={setWallpaper} />
            </>
          ) : section === "dock" ? (
            <>
              <Card title={t.groupAppearance}>
                <VisualChoices<DockPosition>
                  label={t.dockPosition}
                  value={config.dockPosition}
                  options={[
                    { value: "left", label: t.dockPositionLeft, preview: <DockPreview position="left" iconSize={config.iconSize} wallpaper={wallpaper} /> },
                    { value: "bottom", label: t.dockPositionBottom, preview: <DockPreview position="bottom" iconSize={config.iconSize} wallpaper={wallpaper} /> },
                    { value: "right", label: t.dockPositionRight, preview: <DockPreview position="right" iconSize={config.iconSize} wallpaper={wallpaper} /> },
                  ]}
                  onChange={(dockPosition) => update({ dockPosition })}
                />
                <Row label={t.size}>
                  <Slider
                    label={t.size}
                    value={config.iconSize}
                    min={ICON_SIZE.min}
                    max={ICON_SIZE.max}
                    onChange={(iconSize) => update({ iconSize })}
                    onDragStart={startSliderDrag}
                    onCommit={commitSlider}
                  />
                </Row>
                <VisualChoices<DockDensity>
                  label={t.dockDensity}
                  value={config.dockDensity ?? "normal"}
                  options={[
                    { value: "compact", label: t.dockDensityCompact, preview: <DockDensityPreview density="compact" /> },
                    { value: "normal", label: t.dockDensityNormal, preview: <DockDensityPreview density="normal" /> },
                    { value: "spacious", label: t.dockDensitySpacious, preview: <DockDensityPreview density="spacious" /> },
                  ]}
                  onChange={(dockDensity) => update({ dockDensity })}
                />
                <Row icon={<SettingIcon name="magnification" />} label={t.magnification} hint={t.magnificationHint}>
                  <Toggle
                    label={t.magnification}
                    checked={config.magnification}
                    onChange={(magnification) => update({ magnification })}
                  />
                </Row>
                <SubRow label={t.magnifiedSize} open={config.magnification}>
                  <Slider
                    label={t.magnifiedSize}
                    value={config.magnifiedSize}
                    min={config.iconSize}
                    max={MAX_MAGNIFIED_SIZE}
                    onChange={(magnifiedSize) => update({ magnifiedSize })}
                    onDragStart={startSliderDrag}
                    onCommit={commitSlider}
                  />
                </SubRow>
              </Card>
              <Card title={t.groupBehavior}>
                <Row label={t.taskbarAutoHide} hint={autoHideOn ? t.taskbarAutoHideOnHint : t.taskbarAutoHideOffHint}>
                  <Toggle
                    label={t.taskbarAutoHide}
                    checked={autoHideOn}
                    onChange={(enabled) => update({ autoHide: enabled, smartHide: false, menuBarAutoHide: enabled, menuBarSmartHide: false })}
                  />
                </Row>
                <SubRow label={t.dockAutoHideSpeed} open={autoHideOn}>
                  <Segmented<DockAutoHideSpeed>
                    label={t.dockAutoHideSpeed}
                    value={config.dockAutoHideSpeed ?? "normal"}
                    options={[
                      { value: "smooth", label: t.dockAutoHideSmooth },
                      { value: "normal", label: t.dockDensityNormal },
                      { value: "fast", label: t.genieSpeedFast },
                    ]}
                    onChange={(dockAutoHideSpeed) => update({ dockAutoHideSpeed })}
                  />
                </SubRow>
                <SubRow label={t.taskbarStyle} open={!autoHideOn}>
                  <Segmented<TaskbarStyle>
                    label={t.taskbarStyle}
                    value={taskbarStyle}
                    options={[
                      { value: "clear", label: t.taskbarStyleClear },
                      { value: "frosted", label: t.taskbarStyleFrosted },
                      { value: "opaque", label: t.taskbarStyleOpaque },
                    ]}
                    onChange={(nextStyle) => update({ taskbarStyle: nextStyle })}
                  />
                </SubRow>
                <SubRow label={t.taskbarColor} hint={t.taskbarColorHint} open={!autoHideOn && taskbarStyle !== "clear"}>
                  <div className="color-swatches" role="group" aria-label={t.taskbarColor}>
                    <button
                      type="button"
                      className="color-swatch color-swatch-auto"
                      aria-pressed={config.taskbarColor == null}
                      onClick={() => update({ taskbarColor: null })}
                    >
                      {t.taskbarColorAuto}
                    </button>
                    {TASKBAR_SWATCHES.map((hex) => (
                      <button
                        key={hex}
                        type="button"
                        className="color-swatch"
                        style={{ backgroundColor: hex }}
                        aria-label={hex}
                        aria-pressed={config.taskbarColor?.toLowerCase() === hex}
                        onClick={() => update({ taskbarColor: hex })}
                      />
                    ))}
                    <label className="color-swatch color-swatch-custom" title={t.taskbarColorCustom}>
                      <input
                        type="color"
                        aria-label={t.taskbarColorCustom}
                        value={config.taskbarColor ?? "#18181b"}
                        onChange={(event) => update({ taskbarColor: event.target.value })}
                      />
                    </label>
                  </div>
                </SubRow>
                <SubRow label={t.taskbarClearOnDesktop} hint={t.taskbarClearOnDesktopHint} open={!autoHideOn && taskbarStyle !== "clear"}>
                  <Toggle
                    label={t.taskbarClearOnDesktop}
                    checked={config.taskbarClearOnDesktop ?? false}
                    onChange={(taskbarClearOnDesktop) => update({ taskbarClearOnDesktop })}
                  />
                </SubRow>
                <Row icon={<SettingIcon name="bounce" />} label={t.bounceOnOpen}>
                  <Toggle
                    label={t.bounceOnOpen}
                    checked={config.bounceOnOpen}
                    onChange={(bounceOnOpen) => update({ bounceOnOpen })}
                  />
                </Row>
                <Row icon={<SettingIcon name="mascot" />} label={t.mascot} hint={t.mascotHint}>
                  <Toggle
                    label={t.mascot}
                    checked={config.mascot}
                    onChange={(mascot) => update({ mascot })}
                  />
                </Row>
                <SubRow label={t.mascotCharacter} stacked open={config.mascot}>
                  <VisualChoices<MascotCharacter>
                    label={t.mascotCharacter}
                    hideLabel
                    columns={3}
                    value={config.mascotCharacter ?? "crab"}
                    options={[
                      { value: "crab", label: t.mascotCrab, preview: <MascotPreview character="crab" /> },
                      { value: "cat", label: t.mascotCat, preview: <MascotPreview character="cat" /> },
                      { value: "fox", label: t.mascotFox, preview: <MascotPreview character="fox" /> },
                      { value: "capybara", label: t.mascotCapybara, preview: <MascotPreview character="capybara" /> },
                      { value: "mochi", label: t.mascotMochi, preview: <MascotPreview character="mochi" /> },
                      { value: "girl", label: t.mascotGirl, preview: <MascotPreview character="girl" /> },
                    ]}
                    onChange={(mascotCharacter) => update({ mascotCharacter })}
                  />
                </SubRow>
                <SubRow label={t.mascotBreak} hint={t.mascotBreakHint} open={config.mascot}>
                  <Toggle
                    label={t.mascotBreak}
                    checked={config.mascotBreakReminder ?? false}
                    onChange={(mascotBreakReminder) => update({ mascotBreakReminder })}
                  />
                </SubRow>
                <Row icon={<SettingIcon name="indicators" />} label={t.showIndicators}>
                  <Toggle
                    label={t.showIndicators}
                    checked={config.showIndicators}
                    onChange={(showIndicators) => update({ showIndicators })}
                  />
                </Row>
                <Row label={t.showHoverLabels} hint={t.showHoverLabelsHint}>
                  <Toggle
                    label={t.showHoverLabels}
                    checked={config.showHoverLabels ?? false}
                    onChange={(showHoverLabels) => update({ showHoverLabels })}
                  />
                </Row>
                <SubRow label={t.hoverLabelDelay} open={config.showHoverLabels ?? false}>
                  <Slider
                    label={t.hoverLabelDelay}
                    value={config.hoverLabelDelayMs ?? 400}
                    min={0}
                    max={2000}
                    unit="ms"
                    onChange={(hoverLabelDelayMs) => update({ hoverLabelDelayMs })}
                    onDragStart={startSliderDrag}
                    onCommit={commitSlider}
                  />
                </SubRow>
                <Row icon={<SettingIcon name="recents" />} label={t.showRecents} hint={t.showRecentsHint}>
                  <Toggle
                    label={t.showRecents}
                    checked={config.showRecents}
                    onChange={(showRecents) => update({ showRecents })}
                  />
                </Row>
                <Row icon={<SettingIcon name="jumpList" />} label={t.jumpLists} hint={t.jumpListsHint}>
                  <Toggle
                    label={t.jumpLists}
                    checked={config.jumpLists}
                    onChange={(jumpLists) => update({ jumpLists })}
                  />
                </Row>
              </Card>
              <Card title={t.dockItems}>
                <Row label={t.showStart}>
                  <Toggle label={t.showStart} checked={config.showStart ?? true} onChange={(showStart) => update({ showStart })} />
                </Row>
                <Row label={t.pinExplorer} hint={t.pinExplorerHint}>
                  <Toggle label={t.pinExplorer} checked={config.pinExplorer ?? true} onChange={(pinExplorer) => update({ pinExplorer })} />
                </Row>
                <Row label={t.showDownloads}>
                  <Toggle label={t.showDownloads} checked={config.showDownloads ?? true} onChange={(showDownloads) => update({ showDownloads })} />
                </Row>
                <Row label={t.showTrash}>
                  <Toggle label={t.showTrash} checked={config.showTrash ?? true} onChange={(showTrash) => update({ showTrash })} />
                </Row>
              </Card>
              <Card>
                <Row icon={<SettingIcon name="folder" />} label={t.shortcutsFolder} hint={config.shortcutsFolder ?? t.shortcutsFolderHint}>
                  <div className="push-group">
                    {config.shortcutsFolder ? (
                      <button type="button" className="push" onClick={() => update({ shortcutsFolder: null })}>
                        {t.shortcutsFolderRemove}
                      </button>
                    ) : null}
                    <button type="button" className="push" onClick={chooseFolder}>
                      {t.shortcutsFolderChoose}
                    </button>
                  </div>
                </Row>
              </Card>
              <Card title={t.menuShortcuts}>
                <Row icon={<SettingIcon name="menu" />} label={t.menuShortcutsAdd} hint={menuShortcuts.length > 0 ? t.menuShortcutsHint : t.menuShortcutsEmpty}>
                  <button type="button" className="push" onClick={addMenuShortcut}>
                    {t.menuShortcutsAddButton}
                  </button>
                </Row>
                {menuShortcuts.map((path, index) => (
                  <Row key={path} label={shelfItemName(path)} hint={path}>
                    <div className="push-group">
                      <button
                        type="button"
                        className="push"
                        aria-label={t.menuShortcutsMoveUp}
                        title={t.menuShortcutsMoveUp}
                        disabled={index === 0}
                        onClick={() => moveMenuShortcut(index, -1)}
                      >
                        ↑
                      </button>
                      <button
                        type="button"
                        className="push"
                        aria-label={t.menuShortcutsMoveDown}
                        title={t.menuShortcutsMoveDown}
                        disabled={index === menuShortcuts.length - 1}
                        onClick={() => moveMenuShortcut(index, 1)}
                      >
                        ↓
                      </button>
                      <button
                        type="button"
                        className="push"
                        onClick={() => update({ menuShortcuts: menuShortcuts.filter((item) => item !== path) })}
                      >
                        {t.menuShortcutsRemove}
                      </button>
                    </div>
                  </Row>
                ))}
              </Card>
            </>
          ) : section === "windows" ? (
            <>
              <Card title={t.groupMinimize}>
                <Row icon={<SettingIcon name="genie" />} label={t.genie} hint={t.genieHint}>
                  <Toggle
                    label={t.genie}
                    checked={config.genie}
                    onChange={(genie) => update({ genie })}
                  />
                </Row>
                <SubRow label={t.genieSpeed} open={config.genie} stacked>
                  <VisualChoices<GenieSpeed>
                    label={t.genieSpeed}
                    hideLabel
                    value={config.genieSpeed}
                    options={[
                      { value: "normal", label: t.genieSpeedNormal, preview: <SpeedPreview speed="normal" />, detail: `${durationFormat.format(0.5)} s` },
                      { value: "fast", label: t.genieSpeedFast, preview: <SpeedPreview speed="fast" />, detail: `${durationFormat.format(0.35)} s` },
                      { value: "faster", label: t.genieSpeedFaster, preview: <SpeedPreview speed="faster" />, detail: `${durationFormat.format(0.25)} s` },
                    ]}
                    onChange={(genieSpeed) => update({ genieSpeed })}
                  />
                </SubRow>
                <SubRow label={t.genieOff} hint={t.genieOffHint} open={config.genie && !animations}>
                  <button type="button" className="push" onClick={() => void openAnimationSettings()}>
                    {t.genieOffAction}
                  </button>
                </SubRow>
                <Row icon={<SettingIcon name="windows" />} label={t.showMinimized} hint={t.showMinimizedHint}>
                  <Toggle
                    label={t.showMinimized}
                    checked={config.showMinimized}
                    onChange={(showMinimized) => update({ showMinimized })}
                  />
                </Row>
              </Card>
              <Card>
                <Row label={t.showOtherWorkspaces} hint={t.showOtherWorkspacesHint}>
                  <Toggle
                    label={t.showOtherWorkspaces}
                    checked={config.showOtherWorkspaces ?? false}
                    onChange={(showOtherWorkspaces) => update({ showOtherWorkspaces })}
                  />
                </Row>
              </Card>
            </>
          ) : section === "menubar" ? (
            <>
              <Card>
                <Row icon={<SettingIcon name="menu" />} label={t.menuBarShow} hint={t.menuBarHint}>
                  <Toggle
                    label={t.menuBarShow}
                    checked={config.menuBar}
                    onChange={(menuBar) => update({ menuBar })}
                  />
                </Row>
                <SubRow
                  label={t.islandStyle}
                  stacked
                  open={config.menuBar}
                >
                  <VisualChoices<IslandStyle>
                    label={t.islandStyle}
                    hideLabel
                    value={config.menuBarIslandStyle}
                    options={[
                      { value: "notch", label: t.islandStyleNotch, preview: <IslandPreview style="notch" wallpaper={wallpaper} /> },
                      { value: "bubble", label: t.islandStyleBubble, preview: <IslandPreview style="bubble" wallpaper={wallpaper} /> },
                    ]}
                    onChange={(menuBarIslandStyle) => update({ menuBarIslandStyle })}
                  />
                </SubRow>
                <SubRow label={t.accessoryBattery} hint={t.accessoryBatteryHint} open={config.menuBar}>
                  <Toggle
                    label={t.accessoryBattery}
                    checked={config.accessoryBattery}
                    onChange={(accessoryBattery) => update({ accessoryBattery })}
                  />
                </SubRow>
                <SubRow label={t.menuBarSystemMonitor} hint={t.menuBarSystemMonitorHint} open={config.menuBar}>
                  <Toggle
                    label={t.menuBarSystemMonitor}
                    checked={config.menuBarSystemMonitor ?? false}
                    onChange={(menuBarSystemMonitor) => update({ menuBarSystemMonitor })}
                  />
                </SubRow>
                <SubRow label={t.menuBarNotifications} hint={t.menuBarNotificationsHint} open={config.menuBar}>
                  <Toggle
                    label={t.menuBarNotifications}
                    checked={config.menuBarNotifications ?? false}
                    onChange={(menuBarNotifications) => update({ menuBarNotifications })}
                  />
                </SubRow>
                {(config.menuBarHiddenItems ?? []).length > 0 ? (
                  <SubRow label={t.menuBarHiddenIcons} hint={t.menuBarHiddenIconsHint} open={config.menuBar}>
                    <button type="button" className="push" onClick={() => update({ menuBarHiddenItems: [] })}>
                      {t.menuBarHiddenIconsShowAll}
                    </button>
                  </SubRow>
                ) : null}
                {(config.menuBarHiddenItems ?? []).map((key) => (
                  <SubRow key={key} label={hiddenIconName(t, key)} open={config.menuBar}>
                    <button
                      type="button"
                      className="push"
                      onClick={() => update({
                        menuBarHiddenItems: (config.menuBarHiddenItems ?? []).filter((item) => item !== key),
                      })}
                    >
                      {t.menuBarHiddenIconsShow}
                    </button>
                  </SubRow>
                ))}
                <SubRow label={t.aiToolsShow} open={config.menuBar}>
                  <Toggle label={t.aiToolsShow} checked={config.aiUsage} onChange={(aiUsage) => update({ aiUsage })} />
                </SubRow>
                <SubRow label={t.shelf} open={config.menuBar}>
                  <Toggle
                    label={t.shelf}
                    checked={config.menuBarShelfEnabled ?? true}
                    onChange={(menuBarShelfEnabled) => update({ menuBarShelfEnabled })}
                  />
                </SubRow>
                <SubRow label={t.shelf} hint={shelf.length > 0 ? t.shelfHint : t.shelfEmpty} open={config.menuBar && (config.menuBarShelfEnabled ?? true)}>
                  <div className="push-group">
                    <button type="button" className="push" onClick={() => addToShelf(false)}>
                      {t.shelfAddFile}
                    </button>
                    <button type="button" className="push" onClick={() => addToShelf(true)}>
                      {t.shelfAddFolder}
                    </button>
                  </div>
                </SubRow>
                {shelf.map((path, index) => (
                  <SubRow key={path} label={shelfItemName(path)} hint={path} open={config.menuBar && (config.menuBarShelfEnabled ?? true)}>
                    <div className="push-group">
                      <button
                        type="button"
                        className="push"
                        aria-label={t.shelfMoveLeft}
                        title={t.shelfMoveLeft}
                        disabled={index === 0}
                        onClick={() => moveShelfItem(index, -1)}
                      >
                        ‹
                      </button>
                      <button
                        type="button"
                        className="push"
                        aria-label={t.shelfMoveRight}
                        title={t.shelfMoveRight}
                        disabled={index === shelf.length - 1}
                        onClick={() => moveShelfItem(index, 1)}
                      >
                        ›
                      </button>
                      <button
                        type="button"
                        className="push"
                        onClick={() => update({ menuBarShelf: shelf.filter((item) => item !== path) })}
                      >
                        {t.shelfRemove}
                      </button>
                    </div>
                  </SubRow>
                ))}
                <SubRow label={t.clockTarget} hint={config.menuBarClockTarget ?? t.clockTargetDefault} open={config.menuBar}>
                  <div className="push-group">
                    {config.menuBarClockTarget ? (
                      <button type="button" className="push" onClick={() => update({ menuBarClockTarget: null })}>
                        {t.clockTargetReset}
                      </button>
                    ) : null}
                    <button type="button" className="push" onClick={chooseClockTarget}>
                      {t.clockTargetChoose}
                    </button>
                  </div>
                </SubRow>
              </Card>
            </>
          ) : section === "ai" ? (
            <>
              <Card>
                <Row label={t.aiToolsShow} hint={t.aiToolsShowHint}>
                  <Toggle
                    label={t.aiToolsShow}
                    checked={config.aiUsage}
                    onChange={(aiUsage) => update({ aiUsage })}
                  />
                </Row>
                <SubRow label={t.aiUsagePosition} open={config.aiUsage}>
                  <Segmented<AiUsagePosition>
                    label={t.aiUsagePosition}
                    value={config.aiUsagePosition ?? "right"}
                    options={[
                      { value: "left", label: t.aiUsagePositionLeft },
                      { value: "right", label: t.aiUsagePositionRight },
                    ]}
                    onChange={(aiUsagePosition) => update({ aiUsagePosition })}
                  />
                </SubRow>
                <SubRow label={t.aiUsageInterval} hint={t.aiUsageIntervalHint} open={config.aiUsage}>
                  <Slider
                    label={t.aiUsageInterval}
                    value={config.aiUsageIntervalMinutes ?? 5}
                    min={AI_USAGE_INTERVAL.min}
                    max={AI_USAGE_INTERVAL.max}
                    unit="min"
                    onChange={(aiUsageIntervalMinutes) => update({ aiUsageIntervalMinutes })}
                    onDragStart={startSliderDrag}
                    onCommit={commitSlider}
                  />
                </SubRow>
                <SubRow label={t.aiUsageOnlyRunning} hint={t.aiUsageOnlyRunningHint} open={config.aiUsage}>
                  <Toggle
                    label={t.aiUsageOnlyRunning}
                    checked={config.aiUsageOnlyRunning ?? false}
                    onChange={(aiUsageOnlyRunning) => update({ aiUsageOnlyRunning })}
                  />
                </SubRow>
              </Card>
              {config.aiUsage ? (() => {
                const enabledProviders = new Set(config.aiUsageProviders ?? DEFAULT_AI_PROVIDERS);
                return (
                <Card title={t.aiToolsList}>
                  {AI_PROVIDERS.map((provider) => {
                    const checked = enabledProviders.has(provider);
                    const name = aiProviderName(t, provider);
                    return (
                      <Row key={provider} icon={<AiProviderBadge provider={provider} />} label={name}>
                        <Toggle
                          label={name}
                          checked={checked}
                          onChange={(on) => {
                            const next = new Set(enabledProviders);
                            if (on) next.add(provider);
                            else next.delete(provider);
                            update({
                              aiUsageProviders: AI_PROVIDERS.filter((item) => next.has(item)),
                            });
                          }}
                        />
                      </Row>
                    );
                  })}
                </Card>
                );
              })() : null}
            </>
          ) : (
            <>
              <Card>
                <Row icon={<SettingIcon name="start" />} label={t.autostart}>
                  <Toggle label={t.autostart} checked={autostart} onChange={changeAutostart} />
                </Row>
                <Row icon={<SettingIcon name="language" />} label={t.language}>
                  <Select<Language>
                    label={t.language}
                    value={config.language}
                    options={[
                      { value: "auto", label: t.languageAuto },
                      ...LANGUAGE_OPTIONS,
                    ]}
                    onChange={(language) => update({ language })}
                  />
                </Row>
              </Card>
              <Card title={t.updates}>
                <Row icon={<SettingIcon name="updates" />} label={t.checkUpdates} hint={t.checkUpdatesHint}>
                  <Toggle
                    label={t.checkUpdates}
                    checked={config.checkUpdates}
                    onChange={(checkUpdates) => update({ checkUpdates })}
                  />
                </Row>
                <SubRow label={t.autoUpdate} hint={t.autoUpdateHint} open={config.checkUpdates}>
                  <Toggle
                    label={t.autoUpdate}
                    checked={config.autoUpdate}
                    onChange={(autoUpdate) => update({ autoUpdate })}
                  />
                </SubRow>
                <Row icon={<SettingIcon name="updates" />} label={t.updatesNow} hint={updateHint(t, updateState, version)}>
                  {waiting && updateState.kind !== "installing" ? (
                    <button type="button" className="push push-primary" onClick={() => install(waiting)}>
                      {t.updatesInstall}
                    </button>
                  ) : (
                    <button
                      type="button"
                      className="push"
                      disabled={updateState.kind === "checking" || updateState.kind === "installing"}
                      onClick={recheck}
                    >
                      {t.updatesCheck}
                    </button>
                  )}
                </Row>
              </Card>
              <Card>
                <Row icon={<SettingIcon name="reset" />} label={t.reset} hint={confirmingReset ? t.resetConfirmHint : t.resetHint}>
                  <button
                    type="button"
                    className={confirmingReset ? "push push-danger" : "push"}
                    onClick={reset}
                  >
                    {confirmingReset ? t.resetConfirm : t.resetButton}
                  </button>
                </Row>
              </Card>
            </>
          )}
          {failed ? (
            <p className="error" role="alert">
              {t.saveError}
            </p>
          ) : null}
        </div>
      </main>
    </div>
  );
}

/** A hidden menu bar icon's name: its built-in label, or the app that owns the tray icon. */
/** A shelf entry as Explorer names it: the last part of its path, without `.lnk`/`.exe`. */
function shelfItemName(path: string): string {
  const name = path.replace(/[\\/]+$/, "").split(/[\\/]/).pop() || path;
  return name.replace(/\.(lnk|exe)$/i, "");
}

function hiddenIconName(t: Texts, key: string): string {
  const names: Record<string, string> = t.menuBarIconNames;
  if (Object.hasOwn(names, key)) return names[key];
  const program = key.startsWith("tray:") ? key.slice(5).split(":")[0].replace(/\.exe$/i, "") : "";
  if (!program || program === "?") return t.menuBarHiddenIconsUnknownApp;
  return program.charAt(0).toUpperCase() + program.slice(1);
}

function updateHint(t: Texts, state: UpdateState, version: string): string {
  switch (state.kind) {
    case "off":
      return t.updatesOff;
    case "checking":
      return t.updatesChecking;
    case "current":
      return t.updatesCurrent.replace("{version}", version);
    case "available":
      return t.updatesAvailable.replace("{version}", state.info.version);
    case "installing":
      return t.updatesInstalling;
    case "installFailed":
      return t.updateInstallError;
    case "error":
      return t.updatesError;
  }
}

const SECTIONS: readonly SectionId[] = ["appearance", "dock", "windows", "menubar", "ai", "system"];
const AI_PROVIDERS: readonly AiProvider[] = ["claude", "codex", "antigravity", "gemini", "opencode", "zai"];
const DEFAULT_AI_PROVIDERS: readonly AiProvider[] = ["claude", "codex", "antigravity"];

function aiProviderName(t: Texts, provider: AiProvider): string {
  switch (provider) {
    case "claude": return "Claude";
    case "codex": return "Codex";
    case "antigravity": return "Antigravity";
    case "gemini": return "Gemini";
    case "opencode": return "OpenCode Go";
    case "zai": return t.aiProviderZai;
  }
}

function AiProviderBadge({ provider }: { provider: AiProvider }) {
  const bg: Record<AiProvider, string> = {
    claude: "#d97757",
    codex: "#38bdf8",
    antigravity: "#6366f1",
    gemini: "#6f92ff",
    opencode: "#4aa67e",
    zai: "#4f6ef7",
  };
  const glyph: Record<AiProvider, string> = {
    claude: "C",
    codex: "X",
    antigravity: "A",
    gemini: "G",
    opencode: "O",
    zai: "Z",
  };
  return (
    <svg viewBox="0 0 24 24" width="22" height="22" aria-hidden="true">
      <rect width="24" height="24" rx="6" fill={bg[provider]} />
      <text
        x="12"
        y="16"
        textAnchor="middle"
        fill="#ffffff"
        fontSize="12"
        fontWeight="700"
        fontFamily="system-ui, sans-serif"
      >
        {glyph[provider]}
      </text>
    </svg>
  );
}

const TASKBAR_SWATCHES: readonly string[] = [
  "#18181b",
  "#1e293b",
  "#0f172a",
  "#14281d",
  "#2a1830",
  "#3b1d2a",
  "#e5e7eb",
  "#f4efe6",
];

const THEMES: readonly Appearance[] = ["auto", "light", "dark", "frosted", "clear", "liquidGlass"];

function themeName(t: Texts, theme: Appearance): string {
  switch (theme) {
    case "auto":
      return t.themeAuto;
    case "light":
      return t.themeLight;
    case "dark":
      return t.themeDark;
    case "frosted":
      return t.themeFrosted;
    case "clear":
      return t.themeClear;
    case "liquidGlass":
      return t.themeLiquidGlass;
  }
}

/** Material presets style the shell; only explicit light/dark override Windows' app theme. */
const windowTheme = (theme: Appearance) =>
  theme === "light" || theme === "dark" ? theme : null;

function sectionTitle(t: Texts, section: SectionId): string {
  switch (section) {
    case "appearance":
      return t.appearance;
    case "dock":
      return t.dock;
    case "windows":
      return t.windows;
    case "menubar":
      return t.menuBar;
    case "ai":
      return t.aiTools;
    case "system":
      return t.system;
  }
}

interface NavItemProps {
  section: SectionId;
  active: boolean;
  onSelect: () => void;
  /** Accessible text of a red badge, as macOS shows for a pending update. */
  badge?: string;
  children: string;
}

function NavItem({ section, active, onSelect, badge, children }: NavItemProps) {
  return (
    <button
      type="button"
      className="nav-item"
      aria-current={active ? "page" : undefined}
      onClick={onSelect}
    >
      <SectionIcon section={section} />
      {children}
      {badge ? (
        <span className="nav-badge" role="img" aria-label={badge}>
          1
        </span>
      ) : null}
    </button>
  );
}
