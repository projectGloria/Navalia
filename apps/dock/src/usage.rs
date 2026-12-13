//! Plan quota snapshots for locally active AI clients. Credentials are only
//! read, except that an expired Claude Code token is refreshed and written
//! back the way Claude Code itself does.

use std::{
    env, fs,
    io::{Read, Seek, SeekFrom},
    os::windows::{io::AsRawHandle, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use navalia_shell::http::Client;
use navalia_shell::icons::IconImage;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use windows::Win32::{
    Foundation::{CloseHandle, HANDLE, HWND, LPARAM, WAIT_OBJECT_0, WPARAM},
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        },
        Threading::WaitForSingleObject,
    },
    UI::WindowsAndMessaging::PostMessageW,
};

const DEFAULT_REFRESH_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// How long one refresh may take in the worker. Each request has its own
/// timeout, but a slow machine probing every provider adds them up; past
/// this the worker is ended and the next refresh tries again.
const WORKER_DEADLINE_MS: u32 = 60_000;
/// More than any real snapshot; a larger answer is not read.
const WORKER_OUTPUT_LIMIT: u64 = 1 << 20;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum State {
    Loading,
    Ready,
    SignIn,
    Unavailable,
}

pub(crate) fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

fn now_unix_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let max_day = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if day > max_day {
        return None;
    }
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

/// Parses an RFC 3339 timestamp (`YYYY-MM-DDTHH:MM:SS(.frac)?(Z|[+-]HH:MM)`) into Unix seconds.
pub(crate) fn parse_rfc3339_unix_secs(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() < 20 || !matches!(bytes[10], b'T' | b't' | b' ') {
        return None;
    }
    let parse_num = |range: std::ops::Range<usize>| -> Option<i64> {
        let s = std::str::from_utf8(bytes.get(range)?).ok()?;
        if !s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        s.parse().ok()
    };
    if bytes[4] != b'-' || bytes[7] != b'-' || bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    let year = parse_num(0..4)?;
    let month = parse_num(5..7)?;
    let day = parse_num(8..10)?;
    let hour = parse_num(11..13)?;
    let minute = parse_num(14..16)?;
    let second = parse_num(17..19)?;
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=60).contains(&second) {
        return None;
    }
    let mut rest = &bytes[19..];
    if rest.first() == Some(&b'.') {
        rest = &rest[1..];
        let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
        if digits == 0 {
            return None;
        }
        rest = &rest[digits..];
    }
    let offset_secs = match rest {
        [b'Z'] | [b'z'] => 0i64,
        [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2] => {
            let oh: i64 = std::str::from_utf8(&[*h1, *h2]).ok()?.parse().ok()?;
            let om: i64 = std::str::from_utf8(&[*m1, *m2]).ok()?.parse().ok()?;
            if !(0..=23).contains(&oh) || !(0..=59).contains(&om) {
                return None;
            }
            let total = (oh * 60 + om) * 60;
            if *sign == b'+' { total } else { -total }
        }
        _ => return None,
    };
    let days = days_from_civil(year, month, day)?;
    days.checked_mul(86_400)?
        .checked_add(hour * 3600 + minute * 60 + second.min(59))?
        .checked_sub(offset_secs)
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Window {
    #[serde(default)]
    pub label: Option<String>,
    pub minutes: i64,
    pub used_percent: u8,
    pub resets_at: Option<i64>,
}

impl Window {
    pub fn title(&self) -> String {
        if let Some(label) = &self.label {
            label.clone()
        } else if self.minutes >= 25 * 24 * 60 {
            "30 d".to_owned()
        } else if self.minutes >= 2 * 24 * 60 {
            "7 d".to_owned()
        } else if self.minutes >= 60 {
            format!("{} h", self.minutes / 60)
        } else {
            format!("{} min", self.minutes)
        }
    }

    pub fn reset_text(&self) -> Option<String> {
        self.resets_at
            .and_then(navalia_shell::system::format_local_ddmm_hhmm)
    }

    pub fn left_percent(&self) -> u8 {
        100u8.saturating_sub(self.used_percent.min(100))
    }

    pub fn reset_countdown(&self, now_secs: i64) -> Option<String> {
        let secs = self.resets_at? - now_secs;
        if secs <= 0 {
            return None;
        }
        let total_minutes = (secs + 59) / 60;
        let hours = total_minutes / 60;
        let mins = total_minutes % 60;
        Some(if hours > 0 && mins > 0 {
            format!("{hours}h{mins:02}m")
        } else if hours > 0 {
            format!("{hours}h")
        } else {
            format!("{mins}m")
        })
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderUsage {
    pub state: State,
    pub windows: Vec<Window>,
    pub fetched_at: Option<SystemTime>,
}

impl Default for ProviderUsage {
    fn default() -> Self {
        Self {
            state: State::Loading,
            windows: Vec::new(),
            fetched_at: None,
        }
    }
}

impl ProviderUsage {
    pub fn compact_text(&self) -> String {
        self.compact_text_at(now_unix_secs())
    }

    pub fn compact_text_at(&self, now_secs: i64) -> String {
        if let Some(window) = self.five_hour_window() {
            let left = window.left_percent();
            if left == 0
                && let Some(countdown) = window.reset_countdown(now_secs)
            {
                return countdown;
            }
            format!("{left}%")
        } else {
            "—".to_owned()
        }
    }

    pub fn five_hour_window(&self) -> Option<&Window> {
        self.windows
            .iter()
            .find(|window| (240..=360).contains(&window.minutes))
            .or_else(|| self.windows.first())
    }

    pub fn main_window(&self) -> Option<&Window> {
        self.five_hour_window()
    }

    pub fn age_minutes(&self) -> Option<u64> {
        Some(self.fetched_at?.elapsed().ok()?.as_secs() / 60)
    }
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub providers: [ProviderUsage; Provider::COUNT],
}

impl Snapshot {
    pub fn get(&self, provider: Provider) -> &ProviderUsage {
        &self.providers[provider as usize]
    }

    /// OpenCode's process also serves Zen and unrelated providers. When
    /// filtering by running processes, only real Go or Z.ai quota windows
    /// justify their indicator; a running process alone does not.
    pub fn visible_providers(
        &self,
        mut active: ActiveProviders,
        only_running: bool,
    ) -> ActiveProviders {
        if only_running {
            active.0[Provider::OpenCode as usize] &=
                !self.get(Provider::OpenCode).windows.is_empty();
            active.0[Provider::Zai as usize] &= !self.get(Provider::Zai).windows.is_empty();
        }
        active
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum Provider {
    Claude,
    Codex,
    Antigravity,
    Gemini,
    OpenCode,
    Zai,
}

impl Provider {
    pub const COUNT: usize = 6;
    pub const ALL: [Self; Self::COUNT] = [
        Self::Claude,
        Self::Codex,
        Self::Antigravity,
        Self::Gemini,
        Self::OpenCode,
        Self::Zai,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
            Self::Gemini => "gemini",
            Self::OpenCode => "opencode",
            Self::Zai => "zai",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "antigravity" => Some(Self::Antigravity),
            "gemini" => Some(Self::Gemini),
            "opencode" => Some(Self::OpenCode),
            "zai" => Some(Self::Zai),
            _ => None,
        }
    }

    pub fn from_config(provider: navalia_config::AiProvider) -> Option<Self> {
        match provider {
            navalia_config::AiProvider::Claude => Some(Self::Claude),
            navalia_config::AiProvider::Codex => Some(Self::Codex),
            navalia_config::AiProvider::Antigravity => Some(Self::Antigravity),
            navalia_config::AiProvider::Gemini => Some(Self::Gemini),
            navalia_config::AiProvider::OpenCode => Some(Self::OpenCode),
            navalia_config::AiProvider::Zai => Some(Self::Zai),
            navalia_config::AiProvider::Unknown => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::Codex => "Codex",
            Self::Antigravity => "Antigravity",
            Self::Gemini => "Gemini",
            Self::OpenCode => "OpenCode Go",
            Self::Zai => "Z.ai GLM",
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct ActiveProviders(pub [bool; Provider::COUNT]);

impl ActiveProviders {
    pub fn any(self) -> bool {
        self.0.iter().any(|active| *active)
    }

    pub fn count(self) -> usize {
        self.0.iter().filter(|active| **active).count()
    }

    pub fn has(self, provider: Provider) -> bool {
        self.0[provider as usize]
    }

    pub fn from_config(providers: &[navalia_config::AiProvider]) -> Self {
        let mut active = Self::default();
        for &provider in providers {
            if let Some(p) = Provider::from_config(provider) {
                active.0[p as usize] = true;
            }
        }
        active
    }

    pub fn intersect(self, other: Self) -> Self {
        let mut combined = Self::default();
        for (dst, (a, b)) in combined.0.iter_mut().zip(self.0.iter().zip(other.0)) {
            *dst = *a && b;
        }
        combined
    }

    pub fn to_cli_arg(self) -> String {
        Provider::ALL
            .into_iter()
            .filter(|provider| self.has(*provider))
            .map(Provider::id)
            .collect::<Vec<_>>()
            .join(",")
    }

    pub fn from_cli_arg(arg: &str) -> Self {
        let mut active = Self::default();
        for part in arg.split(',') {
            if let Some(provider) = Provider::from_id(part.trim()) {
                active.0[provider as usize] = true;
            }
        }
        active
    }
}

/// Cached version of [`active_providers`] for frequent UI-thread bar refreshes.
pub fn cached_active_providers() -> ActiveProviders {
    static CACHE: std::sync::OnceLock<Mutex<Option<(Instant, ActiveProviders)>>> =
        std::sync::OnceLock::new();
    const TTL: Duration = Duration::from_secs(5);
    let cell = CACHE.get_or_init(|| Mutex::new(None));
    let guard = cell
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((at, providers)) = *guard
        && at.elapsed() < TTL
    {
        return providers;
    }
    drop(guard);
    let fresh = active_providers();
    let mut guard = cell
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *guard = Some((Instant::now(), fresh));
    fresh
}

/// Only show a provider while its local client is running. A stored login by
/// itself does not imply the client is in use.
pub fn active_providers() -> ActiveProviders {
    // SAFETY: The snapshot handle is closed before this function returns.
    let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return ActiveProviders::default();
    };
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut active = ActiveProviders::default();
    // SAFETY: `entry` has the documented size and belongs to this snapshot.
    if unsafe { Process32FirstW(snapshot, &mut entry) }.is_ok() {
        loop {
            let name_len = entry
                .szExeFile
                .iter()
                .position(|&unit| unit == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..name_len]);
            match name.to_ascii_lowercase().as_str() {
                "claude.exe" => {
                    if !active.has(Provider::Claude) {
                        active.0[Provider::Claude as usize] =
                            claude_process_in_use(entry.th32ProcessID);
                    }
                }
                "codex.exe" => active.0[Provider::Codex as usize] = true,
                "opencode.exe" => {
                    active.0[Provider::OpenCode as usize] = true;
                    active.0[Provider::Zai as usize] = true;
                }
                "zai.exe" => active.0[Provider::Zai as usize] = true,
                "antigravity.exe" | "agy.exe" => active.0[Provider::Antigravity as usize] = true,
                "gemini.exe" => active.0[Provider::Gemini as usize] = true,
                _ => {}
            }
            if active.count() == Provider::COUNT {
                break;
            }
            // SAFETY: The snapshot and entry remain valid for this iteration.
            if unsafe { Process32NextW(snapshot, &mut entry) }.is_err() {
                break;
            }
        }
    }
    // SAFETY: `snapshot` came from CreateToolhelp32Snapshot above.
    unsafe {
        let _ = CloseHandle(snapshot);
    }
    active
}

fn claude_process_in_use(pid: u32) -> bool {
    use windows::Win32::{
        System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
        UI::WindowsAndMessaging::{
            EnumWindows, GWL_EXSTYLE, GetWindowLongPtrW, GetWindowTextLengthW,
            GetWindowThreadProcessId, IsWindowVisible, WS_EX_TOOLWINDOW,
        },
    };
    use windows::core::BOOL;
    static IMAGES: std::sync::OnceLock<Mutex<std::collections::HashMap<PathBuf, bool>>> =
        std::sync::OnceLock::new();
    let path = unsafe {
        OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
            .ok()
            .and_then(|handle| {
                let image = navalia_shell::paths::query_process_image(handle);
                let _ = CloseHandle(handle);
                image.map(PathBuf::from)
            })
    };
    if let Some(path) = path {
        let cache = IMAGES.get_or_init(Default::default);
        let cached = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&path)
            .copied();
        let console = cached.unwrap_or_else(|| {
            // The CLI and Desktop share a filename. Their PE subsystem reliably
            // distinguishes a console client from Electron, independent of install path.
            let Some(console) = console_image(&path) else {
                return false;
            };
            let mut cache = cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if cache.len() >= 32 {
                cache.clear();
            }
            cache.insert(path, console);
            console
        });
        if console {
            return true;
        }
    }
    // Desktop is in use only while it owns an application window (minimized
    // windows count). Background updaters/renderers do not qualify.
    struct Visible {
        pid: u32,
        found: bool,
    }
    unsafe extern "system" fn find(hwnd: HWND, data: LPARAM) -> BOOL {
        let state = unsafe { &mut *(data.0 as *mut Visible) };
        let mut owner = 0;
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut owner));
        }
        if owner == state.pid
            && unsafe { IsWindowVisible(hwnd) }.as_bool()
            && unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } & WS_EX_TOOLWINDOW.0 as isize == 0
            && unsafe { GetWindowTextLengthW(hwnd) } > 0
        {
            state.found = true;
            return BOOL(0);
        }
        BOOL(1)
    }
    let mut state = Visible { pid, found: false };
    // SAFETY: EnumWindows invokes this callback synchronously while `state` lives.
    unsafe {
        let _ = EnumWindows(Some(find), LPARAM((&raw mut state) as isize));
    }
    state.found
}

fn console_image(path: &Path) -> Option<bool> {
    let mut file = fs::File::open(path).ok()?;
    let mut dos = [0u8; 64];
    file.read_exact(&mut dos).ok()?;
    if &dos[..2] != b"MZ" {
        return None;
    }
    let offset = u32::from_le_bytes(dos[60..64].try_into().ok()?);
    if !(64..=1024 * 1024).contains(&offset) {
        return None;
    }
    file.seek(SeekFrom::Start(u64::from(offset))).ok()?;
    let mut pe = [0u8; 94];
    file.read_exact(&mut pe).ok()?;
    if &pe[..4] != b"PE\0\0" {
        return None;
    }
    Some(u16::from_le_bytes([pe[92], pe[93]]) == 3)
}

pub fn logo(provider: Provider) -> Option<&'static IconImage> {
    static CLAUDE: std::sync::OnceLock<Option<IconImage>> = std::sync::OnceLock::new();
    static CODEX: std::sync::OnceLock<Option<IconImage>> = std::sync::OnceLock::new();
    static ANTIGRAVITY: std::sync::OnceLock<Option<IconImage>> = std::sync::OnceLock::new();
    static GEMINI: std::sync::OnceLock<Option<IconImage>> = std::sync::OnceLock::new();
    static OPENCODE: std::sync::OnceLock<Option<IconImage>> = std::sync::OnceLock::new();
    static ZAI: std::sync::OnceLock<Option<IconImage>> = std::sync::OnceLock::new();
    match provider {
        Provider::Claude => CLAUDE
            .get_or_init(|| decode_logo(include_bytes!("../../../assets/usage/claude.png")))
            .as_ref(),
        Provider::Codex => CODEX
            .get_or_init(|| decode_logo(include_bytes!("../../../assets/usage/codex.png")))
            .as_ref(),
        Provider::Antigravity => ANTIGRAVITY
            .get_or_init(|| decode_logo(include_bytes!("../../../assets/usage/antigravity.png")))
            .as_ref(),
        Provider::Gemini => GEMINI
            .get_or_init(|| decode_logo(include_bytes!("../../../assets/usage/gemini.png")))
            .as_ref(),
        Provider::OpenCode => OPENCODE
            .get_or_init(|| decode_logo(include_bytes!("../../../assets/usage/opencode.png")))
            .as_ref(),
        Provider::Zai => ZAI
            .get_or_init(|| decode_logo(include_bytes!("../../../assets/usage/zai.png")))
            .as_ref(),
    }
}

fn decode_logo(bytes: &[u8]) -> Option<IconImage> {
    navalia_shell::imagery::decode(bytes, 128, 1_000_000)
}

pub struct Monitor {
    current: Arc<Mutex<Snapshot>>,
    running: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    interval: Duration,
    last_started: Option<Instant>,
    last_active: ActiveProviders,
    hwnd: isize,
    changed_message: u32,
}

impl Monitor {
    pub fn new(hwnd: isize, changed_message: u32) -> Self {
        Self {
            current: Arc::new(Mutex::new(Snapshot::default())),
            running: Arc::new(AtomicBool::new(false)),
            alive: Arc::new(AtomicBool::new(true)),
            interval: DEFAULT_REFRESH_INTERVAL,
            last_started: None,
            last_active: ActiveProviders::default(),
            hwnd,
            changed_message,
        }
    }

    pub fn set_interval(&mut self, interval: Duration) {
        self.interval = interval;
    }

    pub fn snapshot(&self) -> Snapshot {
        self.current
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn is_refreshing(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    pub fn mark_inactive(&mut self) {
        self.last_active = ActiveProviders::default();
    }

    pub fn refresh(&mut self, targets: ActiveProviders, force: bool) {
        if self.running.swap(true, Ordering::AcqRel) {
            return;
        }
        if !targets.any() {
            self.running.store(false, Ordering::Release);
            self.mark_inactive();
            return;
        }
        if !force
            && targets == self.last_active
            && self
                .last_started
                .is_some_and(|then| then.elapsed() < self.interval)
        {
            self.running.store(false, Ordering::Release);
            return;
        }
        self.last_started = Some(Instant::now());
        self.last_active = targets;
        if !has_any_local_source(targets) {
            let mut stored = self
                .current
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (index, previous) in stored.providers.iter_mut().enumerate() {
                let provider = Provider::ALL[index];
                if targets.has(provider) {
                    let fallback = match provider {
                        Provider::Antigravity | Provider::Gemini => unavailable(),
                        Provider::Claude | Provider::Codex | Provider::OpenCode | Provider::Zai => {
                            sign_in()
                        }
                    };
                    merge(previous, fallback);
                }
            }
            self.running.store(false, Ordering::Release);
            return;
        }
        let current = Arc::clone(&self.current);
        let running = Arc::clone(&self.running);
        let alive = Arc::clone(&self.alive);
        let hwnd = self.hwnd;
        let message = self.changed_message;
        thread::spawn(move || {
            let fetched = fetch_in_child(targets);
            {
                let mut stored = current
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for (previous, fetched) in stored.providers.iter_mut().zip(fetched.providers) {
                    merge(previous, fetched);
                }
            }
            running.store(false, Ordering::Release);
            if alive.load(Ordering::Acquire) {
                // SAFETY: The window is owned by the live menu bar; posting is asynchronous.
                unsafe {
                    let _ = PostMessageW(Some(HWND(hwnd as *mut _)), message, WPARAM(0), LPARAM(0));
                }
            }
        });
    }
}

pub fn worker_main(filter: Option<&str>) -> anyhow::Result<()> {
    navalia_shell::power::run_as_background_process();
    let active = filter.map_or_else(active_providers, ActiveProviders::from_cli_arg);
    serde_json::to_writer(std::io::stdout().lock(), &fetch_all(active))?;
    Ok(())
}

/// Opens the provider's native sign-in flow (interactive CLI terminal or app/portal).
pub fn launch_sign_in(provider: Provider) {
    let open_cli = |command: &str| {
        let _ = Command::new("cmd")
            .args(["/c", "start", "", "cmd", "/k", command])
            .creation_flags(0x0800_0000)
            .spawn();
    };
    match provider {
        Provider::Claude => open_cli("claude auth login"),
        Provider::Codex => open_cli("codex login"),
        Provider::Antigravity => {
            if navalia_shell::launcher::open("antigravity://").is_err() {
                let _ = Command::new("cmd")
                    .args(["/c", "start", "", "antigravity"])
                    .creation_flags(0x0800_0000)
                    .spawn();
            }
        }
        Provider::Gemini => open_cli("gemini"),
        Provider::OpenCode => open_cli("opencode auth login"),
        Provider::Zai => {
            let _ = navalia_shell::launcher::open("https://z.ai");
        }
    }
}

fn fetch_in_child(targets: ActiveProviders) -> Snapshot {
    run_worker(targets).unwrap_or_else(unavailable_snapshot)
}

/// Runs the worker in a job (it ends with the dock) and under a deadline,
/// so a stuck request can never keep later refreshes from starting.
fn run_worker(targets: ActiveProviders) -> Option<Snapshot> {
    let job = crate::accessories::WorkerJob::new().ok()?;
    let filter = targets.to_cli_arg();
    let mut cmd = Command::new(env::current_exe().ok()?);
    cmd.arg("--usage-worker");
    if !filter.is_empty() {
        cmd.arg(filter);
    }
    let mut child = cmd
        .creation_flags(0x0800_0000)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stop = |child: &mut std::process::Child| {
        let _ = child.kill();
        let _ = child.wait();
    };
    if job.assign(&child).is_err() {
        stop(&mut child);
        return None;
    }
    let Some(stdout) = child.stdout.take() else {
        stop(&mut child);
        return None;
    };
    // Read while waiting: a snapshot larger than the pipe's buffer would
    // otherwise block the worker until the deadline.
    let reader = thread::spawn(move || {
        let mut output = Vec::new();
        let _ = stdout.take(WORKER_OUTPUT_LIMIT).read_to_end(&mut output);
        output
    });
    // SAFETY: The child's handle stays valid until `child` is dropped.
    let finished =
        unsafe { WaitForSingleObject(HANDLE(child.as_raw_handle()), WORKER_DEADLINE_MS) }
            == WAIT_OBJECT_0;
    if !finished {
        navalia_shell::log::line("AI usage worker exceeded its deadline");
        let _ = child.kill();
    }
    let status = child.wait().ok()?;
    let output = reader.join().ok()?;
    if !finished || !status.success() {
        return None;
    }
    serde_json::from_slice(&output).ok()
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
    }
}

fn merge(previous: &mut ProviderUsage, fetched: ProviderUsage) {
    if fetched.state == State::Unavailable && !previous.windows.is_empty() {
        previous.state = State::Unavailable;
    } else {
        *previous = fetched;
    }
}

fn fetch_all(active: ActiveProviders) -> Snapshot {
    let fetch_one = |provider: Provider| -> ProviderUsage {
        let make_client = || {
            Client::new(concat!("Navalia/", env!("CARGO_PKG_VERSION"), " (usage)"))
                .ok()
                .map(|client| {
                    client
                        .with_https_only(true)
                        .with_timeout(Duration::from_secs(6))
                })
        };
        match provider {
            Provider::Claude => make_client().map_or_else(unavailable, |c| fetch_claude(&c)),
            Provider::Codex => make_client().map_or_else(unavailable, |c| fetch_codex(&c)),
            Provider::Antigravity => fetch_antigravity().unwrap_or_else(unavailable),
            Provider::Gemini => make_client().map_or_else(unavailable, |c| fetch_gemini(&c)),
            Provider::OpenCode => make_client().map_or_else(unavailable, |c| fetch_opencode(&c)),
            Provider::Zai => make_client().map_or_else(unavailable, |c| fetch_zai(&c)),
        }
    };
    let mut results: [ProviderUsage; Provider::ALL.len()] =
        std::array::from_fn(|_| ProviderUsage::default());
    std::thread::scope(|scope| {
        let handles: Vec<_> = Provider::ALL
            .into_iter()
            .enumerate()
            .filter(|(_, provider)| active.has(*provider))
            .map(|(index, provider)| (index, scope.spawn(move || fetch_one(provider))))
            .collect();
        for (index, handle) in handles {
            if let Ok(usage) = handle.join() {
                results[index] = usage;
            }
        }
    });
    Snapshot { providers: results }
}

fn has_any_local_source(targets: ActiveProviders) -> bool {
    Provider::ALL
        .into_iter()
        .any(|provider| targets.has(provider) && has_local_source(provider))
}

fn has_local_source(provider: Provider) -> bool {
    let home_dir = home();
    match provider {
        Provider::Claude => env::var_os("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .or_else(|| home_dir.map(|path| path.join(".claude")))
            .is_some_and(|root| root.join(".credentials.json").exists()),
        Provider::Codex => env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .or_else(|| home_dir.map(|path| path.join(".codex")))
            .is_some_and(|root| {
                root.join("auth.json").exists()
                    || root.join("sessions").is_dir()
                    || root.join("archived_sessions").is_dir()
            }),
        Provider::Antigravity => home_dir
            .map(|path| path.join(".gemini/antigravity/daemon"))
            .and_then(|dir| fs::read_dir(dir).ok())
            .is_some_and(|mut entries| {
                entries.any(|entry| {
                    entry.ok().is_some_and(|entry| {
                        entry
                            .file_name()
                            .to_str()
                            .is_some_and(|name| name.starts_with("hub_") && name.ends_with(".json"))
                    })
                })
            }),
        Provider::Gemini => {
            home_dir.is_some_and(|path| path.join(".gemini/oauth_creds.json").exists())
        }
        Provider::OpenCode => {
            env::var("OPENCODE_API_KEY")
                .ok()
                .is_some_and(|key| opencode_usable_key(&key).is_some())
                || opencode_auth_path(
                    env::var_os("XDG_DATA_HOME").map(PathBuf::from).as_deref(),
                    home_dir.as_deref(),
                )
                .is_some_and(|path| path.exists())
        }
        Provider::Zai => {
            env::var("ZAI_API_KEY")
                .ok()
                .or_else(|| env::var("ZHIPU_API_KEY").ok())
                .is_some_and(|key| zai_usable_key(&key).is_some())
                || zai_auth_paths(
                    env::var_os("XDG_DATA_HOME").map(PathBuf::from).as_deref(),
                    home_dir.as_deref(),
                )
                .into_iter()
                .any(|path| path.exists())
        }
    }
}

fn unavailable_snapshot() -> Snapshot {
    Snapshot {
        providers: std::array::from_fn(|_| unavailable()),
    }
}

fn unavailable() -> ProviderUsage {
    ProviderUsage {
        state: State::Unavailable,
        ..ProviderUsage::default()
    }
}

fn sign_in() -> ProviderUsage {
    ProviderUsage {
        state: State::SignIn,
        ..ProviderUsage::default()
    }
}

fn ready(windows: Vec<Window>) -> ProviderUsage {
    ProviderUsage {
        state: State::Ready,
        windows,
        fetched_at: Some(SystemTime::now()),
    }
}

fn home() -> Option<PathBuf> {
    env::var_os("USERPROFILE").map(PathBuf::from)
}

fn fetch_claude(client: &Client) -> ProviderUsage {
    let Some(root) = env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| home().map(|path| path.join(".claude")))
    else {
        return sign_in();
    };
    let path = root.join(".credentials.json");
    let Ok(contents) = fs::read(&path) else {
        return sign_in();
    };
    let Ok(mut credentials) = serde_json::from_slice::<Value>(&contents) else {
        return unavailable();
    };
    // Claude Code refreshes its token only while it runs, so the stored one
    // is often expired; sending it as-is would read as signed out.
    if claude_token_expired(&credentials, now_unix_millis()) {
        match refresh_claude_token(client, &credentials) {
            ClaudeRefresh::Refreshed(response) => {
                if let Some(updated) =
                    apply_claude_refresh(&credentials, &response, now_unix_millis())
                {
                    // Write it back: the refresh rotates the refresh token, so
                    // keeping it only here would sign Claude Code out.
                    if write_replacing(&path, &updated).is_err() {
                        return unavailable();
                    }
                    credentials = updated;
                }
            }
            ClaudeRefresh::Rejected => return sign_in(),
            ClaudeRefresh::Failed => return unavailable(),
        }
    }
    let Some(token) = credentials
        .pointer("/claudeAiOauth/accessToken")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
    else {
        return sign_in();
    };
    let auth = format!("Bearer {token}");
    let headers = [
        ("Authorization", auth.as_str()),
        ("anthropic-beta", "oauth-2025-04-20"),
    ];
    let Ok(response) = client.get("https://api.anthropic.com/api/oauth/usage", &headers) else {
        return unavailable();
    };
    if response.status() == 401 || response.status() == 403 {
        return sign_in();
    }
    let Ok(body) = response.text() else {
        return unavailable();
    };
    let Ok(value) = serde_json::from_str::<Value>(&body) else {
        return unavailable();
    };
    let windows = parse_claude(&value);
    if windows.is_empty() {
        unavailable()
    } else {
        ready(windows)
    }
}

/// Claude Code's OAuth client and token endpoint, as its CLI uses them.
const CLAUDE_TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
const CLAUDE_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
/// Refresh a little early so the token cannot expire mid-request.
const CLAUDE_EXPIRY_MARGIN_MS: i64 = 60_000;

enum ClaudeRefresh {
    Refreshed(Value),
    /// The refresh token itself was refused: only signing in again helps.
    Rejected,
    Failed,
}

/// `true` when the stored access token has expired (or is about to). A file
/// without `expiresAt` is used as-is.
fn claude_token_expired(credentials: &Value, now_ms: i64) -> bool {
    credentials
        .pointer("/claudeAiOauth/expiresAt")
        .and_then(Value::as_i64)
        .is_some_and(|expires_at| expires_at <= now_ms + CLAUDE_EXPIRY_MARGIN_MS)
}

fn refresh_claude_token(client: &Client, credentials: &Value) -> ClaudeRefresh {
    let Some(refresh_token) = credentials
        .pointer("/claudeAiOauth/refreshToken")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
    else {
        return ClaudeRefresh::Rejected;
    };
    let mut body = serde_json::json!({
        "grant_type": "refresh_token",
        "refresh_token": refresh_token,
        "client_id": CLAUDE_CLIENT_ID,
    });
    if let Some(scopes) = credentials
        .pointer("/claudeAiOauth/scopes")
        .and_then(Value::as_array)
    {
        let scope = scopes
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" ");
        if !scope.is_empty() {
            body["scope"] = Value::String(scope);
        }
    }
    let Ok(body) = serde_json::to_vec(&body) else {
        return ClaudeRefresh::Failed;
    };
    let headers = [("Content-Type", "application/json")];
    let Ok(response) = client.post(CLAUDE_TOKEN_URL, &headers, &body) else {
        return ClaudeRefresh::Failed;
    };
    if matches!(response.status(), 400 | 401 | 403) {
        return ClaudeRefresh::Rejected;
    }
    response
        .text()
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .map_or(ClaudeRefresh::Failed, ClaudeRefresh::Refreshed)
}

/// The credentials with the refreshed token in place, every other field kept.
/// `None` if the response carries no usable access token.
fn apply_claude_refresh(credentials: &Value, response: &Value, now_ms: i64) -> Option<Value> {
    let access_token = response
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())?;
    let expires_in = response.get("expires_in").and_then(Value::as_i64)?;
    let mut updated = credentials.clone();
    let oauth = updated.get_mut("claudeAiOauth")?.as_object_mut()?;
    oauth.insert("accessToken".into(), access_token.into());
    // The server may keep the old refresh token; only a new one replaces it.
    if let Some(refresh_token) = response
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
    {
        oauth.insert("refreshToken".into(), refresh_token.into());
    }
    oauth.insert(
        "expiresAt".into(),
        now_ms
            .saturating_add(expires_in.saturating_mul(1000))
            .into(),
    );
    Some(updated)
}

/// Replaces `path` in one step, so a reader never sees half a file.
fn write_replacing(path: &Path, value: &Value) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(value).map_err(std::io::Error::other)?;
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".navalia.tmp");
    let temporary = PathBuf::from(temporary);
    fs::write(&temporary, bytes)?;
    fs::rename(&temporary, path).inspect_err(|_| {
        let _ = fs::remove_file(&temporary);
    })
}

fn fetch_codex(client: &Client) -> ProviderUsage {
    let Some(root) = env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| home().map(|path| path.join(".codex")))
    else {
        return sign_in();
    };
    let Ok(contents) = fs::read(root.join("auth.json")) else {
        return local_codex(&root).unwrap_or_else(sign_in);
    };
    let Ok(credentials) = serde_json::from_slice::<Value>(&contents) else {
        return local_codex(&root).unwrap_or_else(unavailable);
    };
    let Some(token) = credentials
        .pointer("/tokens/access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
    else {
        return local_codex(&root).unwrap_or_else(sign_in);
    };
    let auth = format!("Bearer {token}");
    let mut headers = Vec::with_capacity(2);
    headers.push(("Authorization", auth.as_str()));
    if let Some(account) = credentials
        .pointer("/tokens/account_id")
        .and_then(Value::as_str)
        .filter(|account| !account.is_empty())
    {
        headers.push(("ChatGPT-Account-ID", account));
    }
    let Ok(response) = client.get("https://chatgpt.com/backend-api/wham/usage", &headers) else {
        return local_codex(&root).unwrap_or_else(unavailable);
    };
    if response.status() == 401 || response.status() == 403 {
        return local_codex(&root).unwrap_or_else(sign_in);
    }
    let Ok(body) = response.text() else {
        return local_codex(&root).unwrap_or_else(unavailable);
    };
    let Ok(value) = serde_json::from_str::<Value>(&body) else {
        return local_codex(&root).unwrap_or_else(unavailable);
    };
    let windows = parse_codex(&value);
    if windows.is_empty() {
        local_codex(&root).unwrap_or_else(|| ready(windows))
    } else {
        ready(windows)
    }
}

fn fetch_opencode(client: &Client) -> ProviderUsage {
    let api_key = env::var("OPENCODE_API_KEY").ok();
    let data_home = env::var_os("XDG_DATA_HOME").map(PathBuf::from);
    let home = home();
    opencode_token(api_key.as_deref(), data_home.as_deref(), home.as_deref())
        .as_deref()
        .map_or_else(sign_in, |token| fetch_opencode_go(client, token))
}

fn fetch_opencode_go(client: &Client, token: &str) -> ProviderUsage {
    let auth = format!("Bearer {token}");
    let headers = [
        ("Authorization", auth.as_str()),
        ("Accept", "application/json"),
    ];
    let Ok(response) = client.get("https://opencode.ai/zen/go/v1/usage", &headers) else {
        return unavailable();
    };
    if response.status() == 401 {
        return sign_in();
    }
    let Ok(body) = response.text() else {
        return unavailable();
    };
    let Ok(value) = serde_json::from_str::<Value>(&body) else {
        return unavailable();
    };
    let windows = parse_opencode(&value);
    if windows.is_empty() {
        unavailable()
    } else {
        ready(windows)
    }
}

fn opencode_auth_path(data_home: Option<&Path>, home: Option<&Path>) -> Option<PathBuf> {
    // OpenCode follows XDG on native Windows too. An explicit data directory
    // is authoritative: never silently reuse a different account from HOME.
    let data = match data_home.filter(|path| !path.as_os_str().is_empty()) {
        Some(path) => {
            if !path.is_absolute() {
                return None;
            }
            path.to_path_buf()
        }
        None => home?.join(".local/share"),
    };
    Some(data.join("opencode/auth.json"))
}

fn opencode_key<'a>(api_key: Option<&'a str>, auth: Option<&'a Value>) -> Option<&'a str> {
    api_key.and_then(opencode_usable_key).or_else(|| {
        // Zen keys do not establish a Go subscription. Never probe a saved
        // Zen-only connection or forward another provider's credentials.
        opencode_entry(auth?, "opencode-go")
    })
}

fn opencode_usable_key(key: &str) -> Option<&str> {
    let key = key.trim();
    (!key.is_empty()
        && key != "opencode-oauth-dummy-key"
        && !key
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control()))
    .then_some(key)
}

fn opencode_entry<'a>(auth: &'a Value, id: &str) -> Option<&'a str> {
    let entry = auth.get(id)?;
    (entry.get("type")?.as_str()? == "api")
        .then(|| entry.get("key")?.as_str().and_then(opencode_usable_key))?
}

fn read_opencode_auth(path: &Path) -> Option<Value> {
    let file = fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(256 * 1024).read_to_end(&mut bytes).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn opencode_token(
    api_key: Option<&str>,
    data_home: Option<&Path>,
    home: Option<&Path>,
) -> Option<String> {
    if let Some(key) = opencode_key(api_key, None) {
        return Some(key.to_owned());
    }
    let path = opencode_auth_path(data_home, home)?;
    let auth = read_opencode_auth(&path)?;
    opencode_key(None, Some(&auth)).map(str::to_owned)
}

fn parse_opencode(value: &Value) -> Vec<Window> {
    let Some(usage) = value.get("usage") else {
        return Vec::new();
    };
    [
        ("rolling", 300),
        ("weekly", 10_080),
        ("monthly", 30 * 24 * 60),
    ]
    .into_iter()
    .filter_map(|(name, minutes)| {
        let lane = usage.get(name)?;
        let used_percent = lane.get("percent").and_then(percent).or_else(|| {
            let used = lane.get("used")?.as_f64()?;
            let limit = lane.get("limit")?.as_f64()?;
            (limit > 0.0).then(|| (used * 100.0 / limit).clamp(0.0, 100.0).round() as u8)
        })?;
        let resets_at = lane
            .get("resetsAt")
            .or_else(|| lane.get("resets_at"))
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_unix_secs)
            .or_else(|| {
                lane.get("resetInSec")
                    .or_else(|| lane.get("reset_in_sec"))
                    .and_then(Value::as_i64)
                    .filter(|seconds| *seconds >= 0)
                    .and_then(|seconds| now_unix_secs().checked_add(seconds))
            });
        Some(Window {
            label: None,
            minutes,
            used_percent,
            resets_at,
        })
    })
    .collect()
}

fn fetch_zai(client: &Client) -> ProviderUsage {
    let api_key = env::var("ZAI_API_KEY")
        .ok()
        .or_else(|| env::var("ZHIPU_API_KEY").ok());
    let data_home = env::var_os("XDG_DATA_HOME").map(PathBuf::from);
    let home = home();
    zai_token(api_key.as_deref(), data_home.as_deref(), home.as_deref())
        .as_deref()
        .map_or_else(sign_in, |token| fetch_zai_quota(client, token))
}

fn fetch_zai_quota(client: &Client, token: &str) -> ProviderUsage {
    for endpoint in [
        "https://api.z.ai/api/monitor/usage/quota/limit",
        "https://open.bigmodel.cn/api/monitor/usage/quota/limit",
    ] {
        let headers = [("Authorization", token), ("Accept", "application/json")];
        let Ok(response) = client.get(endpoint, &headers) else {
            continue;
        };
        let status = response.status();
        if status == 401 || status == 403 {
            return sign_in();
        }
        let Ok(body) = response.text() else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&body) else {
            continue;
        };
        let windows = parse_zai(&value);
        if !windows.is_empty() {
            return ready(windows);
        }
    }
    unavailable()
}

fn zai_auth_paths(data_home: Option<&Path>, home: Option<&Path>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(path) = data_home.filter(|p| !p.as_os_str().is_empty()) {
        if path.is_absolute() {
            paths.push(path.join("opencode/auth.json"));
        }
    } else if let Some(home) = home {
        paths.push(home.join(".local/share/opencode/auth.json"));
    }
    if let Some(local_app_data) = env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        let p = local_app_data.join("opencode/auth.json");
        if !paths.contains(&p) {
            paths.push(p);
        }
    }
    if let Some(app_data) = env::var_os("APPDATA").map(PathBuf::from) {
        let p = app_data.join("opencode/auth.json");
        if !paths.contains(&p) {
            paths.push(p);
        }
    }
    paths
}

fn zai_usable_key(key: &str) -> Option<&str> {
    let key = key.trim();
    (!key.is_empty()
        && key != "opencode-oauth-dummy-key"
        && !key
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control()))
    .then_some(key)
}

fn zai_entry<'a>(auth: &'a Value, id: &str) -> Option<&'a str> {
    let entry = auth.get(id)?;
    if entry
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|t| t != "api")
    {
        return None;
    }
    entry.get("key")?.as_str().and_then(zai_usable_key)
}

fn zai_key<'a>(api_key: Option<&'a str>, auth: Option<&'a Value>) -> Option<&'a str> {
    api_key.and_then(zai_usable_key).or_else(|| {
        let auth = auth?;
        zai_entry(auth, "zai-coding-plan").or_else(|| zai_entry(auth, "zai"))
    })
}

fn zai_token(
    api_key: Option<&str>,
    data_home: Option<&Path>,
    home: Option<&Path>,
) -> Option<String> {
    if let Some(key) = zai_key(api_key, None) {
        return Some(key.to_owned());
    }
    for path in zai_auth_paths(data_home, home) {
        if let Some(auth) = read_opencode_auth(&path)
            && let Some(key) = zai_key(None, Some(&auth))
        {
            return Some(key.to_owned());
        }
    }
    None
}

fn parse_zai(value: &Value) -> Vec<Window> {
    if value.get("success").and_then(Value::as_bool) != Some(true) {
        return Vec::new();
    }
    let code = value.get("code").and_then(Value::as_i64).unwrap_or(0);
    if code != 200 {
        return Vec::new();
    }
    let Some(limits) = value.pointer("/data/limits").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut windows = Vec::new();
    for entry in limits {
        let limit_type = entry.get("type").and_then(Value::as_str).unwrap_or("");
        if limit_type != "TOKENS_LIMIT" {
            continue;
        }
        let unit = entry.get("unit").and_then(Value::as_i64);
        let number = entry.get("number").and_then(Value::as_i64);
        let minutes = match (unit, number) {
            (Some(3), Some(5)) => 300,
            (Some(6), Some(1)) => 10_080,
            _ => continue,
        };
        let used_percent = entry.get("percentage").and_then(percent).or_else(|| {
            let current = entry
                .get("currentValue")
                .and_then(Value::as_f64)
                .or_else(|| entry.get("usage").and_then(Value::as_f64))?;
            let remaining = entry.get("remaining").and_then(Value::as_f64)?;
            let total = current + remaining;
            (total > 0.0).then(|| (current * 100.0 / total).clamp(0.0, 100.0).round() as u8)
        });
        let Some(used_percent) = used_percent else {
            continue;
        };
        let resets_at = entry
            .get("nextResetTime")
            .and_then(Value::as_i64)
            .map(|ms| ms.div_euclid(1000));
        windows.push(Window {
            label: None,
            minutes,
            used_percent,
            resets_at,
        });
    }
    windows.sort_unstable_by_key(|window| window.minutes);
    windows
}

fn fetch_gemini(client: &Client) -> ProviderUsage {
    let Some(path) = home().map(|path| path.join(".gemini/oauth_creds.json")) else {
        return unavailable();
    };
    let Ok(contents) = fs::read(path) else {
        return unavailable();
    };
    let Ok(auth) = serde_json::from_slice::<Value>(&contents) else {
        return unavailable();
    };
    let Some(token) = auth
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
    else {
        return sign_in();
    };
    if auth
        .get("expiry_date")
        .and_then(Value::as_i64)
        .is_some_and(|expiry_ms| expiry_ms < now_unix_millis() + 60_000)
    {
        return sign_in();
    }
    let auth_header = format!("Bearer {token}");
    let headers = [
        ("Authorization", auth_header.as_str()),
        ("Content-Type", "application/json"),
    ];
    let project = client
        .post(
            "https://cloudcode-pa.googleapis.com/v1internal:loadCodeAssist",
            &headers,
            br#"{"metadata":{"ideType":"GEMINI_CLI","pluginType":"GEMINI"}}"#,
        )
        .ok()
        .filter(navalia_shell::http::Response::is_success)
        .and_then(|response| response.text().ok())
        .and_then(|body| serde_json::from_str::<Value>(&body).ok())
        .and_then(|value| value.get("cloudaicompanionProject").cloned())
        .and_then(|value| value.as_str().map(str::to_owned));
    let body = project.map_or_else(
        || "{}".to_owned(),
        |project| serde_json::json!({"project": project}).to_string(),
    );
    let Ok(response) = client.post(
        "https://cloudcode-pa.googleapis.com/v1internal:retrieveUserQuota",
        &headers,
        body.as_bytes(),
    ) else {
        return unavailable();
    };
    if matches!(response.status(), 401 | 403) {
        return unavailable();
    }
    let Ok(body) = response.text() else {
        return unavailable();
    };
    let Ok(value) = serde_json::from_str::<Value>(&body) else {
        return unavailable();
    };
    let windows = parse_gemini(&value);
    if windows.is_empty() {
        unavailable()
    } else {
        ready(windows)
    }
}

fn fetch_antigravity() -> Option<ProviderUsage> {
    let daemon = home()?.join(".gemini/antigravity/daemon");
    let mut files = fs::read_dir(daemon)
        .ok()?
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("hub_") && name.ends_with(".json"))
        })
        .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path())))
        .collect::<Vec<_>>();
    files.sort_unstable_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    let client = Client::new(concat!("Navalia/", env!("CARGO_PKG_VERSION"), " (usage)"))
        .ok()?
        .with_https_only(false)
        .with_allow_insecure_localhost(true)
        .with_timeout(Duration::from_millis(700));
    for (_, path) in files.into_iter().take(8) {
        let Ok(contents) = fs::read(path) else {
            continue;
        };
        let Ok(info) = serde_json::from_slice::<Value>(&contents) else {
            continue;
        };
        let Some(token) = info.get("csrfToken").and_then(Value::as_str) else {
            continue;
        };
        if token.is_empty() || token.len() > 512 {
            continue;
        }
        for (scheme, port) in [
            ("https", info.get("httpsPort").and_then(Value::as_u64)),
            ("http", info.get("httpPort").and_then(Value::as_u64)),
        ] {
            let Some(port) = port.filter(|port| (1..=65535).contains(port)) else {
                continue;
            };
            for method in [
                "RetrieveUserQuotaSummary",
                "GetUserStatus",
                "GetCommandModelConfigs",
            ] {
                let endpoint = format!(
                    "{scheme}://127.0.0.1:{port}/exa.language_server_pb.LanguageServerService/{method}"
                );
                let headers = [
                    ("X-Codeium-Csrf-Token", token),
                    ("Connect-Protocol-Version", "1"),
                    ("Content-Type", "application/json"),
                ];
                let Ok(response) = client.post(
                    &endpoint,
                    &headers,
                    br#"{"metadata":{"ideName":"antigravity","extensionName":"antigravity","locale":"en","ideVersion":"unknown"}}"#,
                ) else {
                    continue;
                };
                let Ok(body) = response.text() else {
                    continue;
                };
                let Ok(value) = serde_json::from_str::<Value>(&body) else {
                    continue;
                };
                let windows = if method == "RetrieveUserQuotaSummary" {
                    parse_antigravity(&value)
                } else {
                    parse_antigravity_legacy(&value)
                };
                if !windows.is_empty() {
                    return Some(ready(windows));
                }
            }
        }
    }
    None
}

fn parse_antigravity(value: &Value) -> Vec<Window> {
    let groups = value
        .pointer("/response/groups")
        .or_else(|| value.get("groups"))
        .and_then(Value::as_array);
    let Some(groups) = groups else {
        return Vec::new();
    };
    let mut windows = Vec::new();
    for group in groups {
        let name = group
            .get("displayName")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !name.to_ascii_lowercase().contains("gemini") {
            continue;
        }
        let Some(buckets) = group.get("buckets").and_then(Value::as_array) else {
            continue;
        };
        for bucket in buckets {
            let id = bucket.get("bucketId").and_then(Value::as_str).unwrap_or("");
            let cadence = bucket.get("window").and_then(Value::as_str).unwrap_or(id);
            let minutes = match cadence.to_ascii_lowercase().as_str() {
                "5h" | "gemini-5h" => 300,
                "weekly" | "week" | "7d" | "gemini-weekly" => 10_080,
                _ => continue,
            };
            let fraction = bucket
                .pointer("/remaining/remainingFraction")
                .or_else(|| bucket.get("remainingFraction"))
                .and_then(Value::as_f64);
            let Some(fraction) =
                fraction.filter(|value| value.is_finite() && (0.0..=1.0).contains(value))
            else {
                continue;
            };
            let resets_at = bucket
                .pointer("/remaining/resetTime")
                .or_else(|| bucket.get("resetTime"))
                .and_then(Value::as_str)
                .and_then(parse_rfc3339_unix_secs);
            windows.push(Window {
                label: None,
                minutes,
                used_percent: ((1.0 - fraction) * 100.0).round() as u8,
                resets_at,
            });
        }
    }
    windows.sort_unstable_by_key(|window| window.minutes);
    windows
}

fn parse_antigravity_legacy(value: &Value) -> Vec<Window> {
    let configs = value
        .pointer("/userStatus/cascadeModelConfigData/clientModelConfigs")
        .or_else(|| value.get("clientModelConfigs"))
        .and_then(Value::as_array);
    let Some(configs) = configs else {
        return Vec::new();
    };
    ["Pro", "Flash"]
        .into_iter()
        .filter_map(|family| {
            let (_, model) = configs
                .iter()
                .filter(|model| {
                    let label = model
                        .get("label")
                        .or_else(|| model.get("displayName"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    label.contains("gemini")
                        && label.contains(&family.to_ascii_lowercase())
                        && !label.contains("lite")
                        && !label.contains("image")
                })
                .filter_map(|model| {
                    let fraction = model.pointer("/quotaInfo/remainingFraction")?.as_f64()?;
                    (fraction.is_finite() && (0.0..=1.0).contains(&fraction))
                        .then_some((fraction, model))
                })
                .min_by(|left, right| left.0.total_cmp(&right.0))?;
            let fraction = model.pointer("/quotaInfo/remainingFraction")?.as_f64()?;
            let resets_at = model
                .pointer("/quotaInfo/resetTime")
                .and_then(Value::as_str)
                .and_then(parse_rfc3339_unix_secs);
            Some(Window {
                label: Some(family.to_owned()),
                minutes: 0,
                used_percent: ((1.0 - fraction) * 100.0).round() as u8,
                resets_at,
            })
        })
        .collect()
}

fn parse_gemini(value: &Value) -> Vec<Window> {
    let Some(buckets) = value.get("buckets").and_then(Value::as_array) else {
        return Vec::new();
    };
    ["Pro", "Flash"]
        .into_iter()
        .filter_map(|family| {
            let bucket = buckets
                .iter()
                .filter(|bucket| {
                    bucket
                        .get("modelId")
                        .and_then(Value::as_str)
                        .is_some_and(|model| {
                            let model = model.to_ascii_lowercase();
                            if family == "Pro" {
                                model.contains("pro")
                            } else {
                                model.contains("flash") && !model.contains("flash-lite")
                            }
                        })
                })
                .filter_map(|bucket| {
                    let remaining = bucket.get("remainingFraction")?.as_f64()?;
                    (remaining.is_finite() && (0.0..=1.0).contains(&remaining))
                        .then_some((remaining, bucket))
                })
                .min_by(|left, right| left.0.total_cmp(&right.0))?;
            let resets_at = bucket
                .1
                .get("resetTime")
                .and_then(Value::as_str)
                .and_then(parse_rfc3339_unix_secs);
            Some(Window {
                label: Some(family.to_owned()),
                minutes: 0,
                used_percent: ((1.0 - bucket.0) * 100.0).round() as u8,
                resets_at,
            })
        })
        .collect()
}

fn local_codex(root: &std::path::Path) -> Option<ProviderUsage> {
    let mut recent = Vec::new();
    let mut pending = vec![root.join("sessions"), root.join("archived_sessions")];
    while let Some(folder) = pending.pop() {
        let Ok(entries) = fs::read_dir(folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if path
                .extension()
                .is_some_and(|extension| extension == "jsonl")
            {
                let modified = entry
                    .metadata()
                    .ok()
                    .and_then(|metadata| metadata.modified().ok());
                if let Some(modified) = modified {
                    recent.push((modified, path));
                }
            }
        }
    }
    recent.sort_unstable_by_key(|entry| std::cmp::Reverse(entry.0));
    for (_, path) in recent.into_iter().take(8) {
        if let Some(snapshot) = scan_rollout(&path) {
            return Some(snapshot);
        }
    }
    None
}

fn scan_rollout(path: &std::path::Path) -> Option<ProviderUsage> {
    let mut file = fs::File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    let start = length.saturating_sub(256 * 1024);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).ok()?;
    let lines = tail.split(|byte| *byte == b'\n');
    for line in lines.rev() {
        if !line.windows(13).any(|part| part == b"\"rate_limits\"") {
            continue;
        }
        let Ok(record) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if record.pointer("/payload/type").and_then(Value::as_str) != Some("token_count") {
            continue;
        }
        let Some(limits) = record.pointer("/payload/rate_limits") else {
            continue;
        };
        let windows = parse_local_codex(limits);
        if windows.is_empty() {
            continue;
        }
        let fetched_at = record
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_unix_secs)
            .and_then(|seconds| u64::try_from(seconds).ok())
            .map(|seconds| UNIX_EPOCH + Duration::from_secs(seconds));
        return Some(ProviderUsage {
            state: State::Ready,
            windows,
            fetched_at,
        });
    }
    None
}

fn parse_local_codex(limits: &Value) -> Vec<Window> {
    ["primary", "secondary"]
        .into_iter()
        .filter_map(|key| {
            let entry = limits.get(key)?;
            let used_percent = percent(entry.get("used_percent")?)?;
            let minutes = entry.get("window_minutes")?.as_i64()?;
            let resets_at = entry.get("resets_at").and_then(Value::as_i64);
            Some(Window {
                label: None,
                minutes,
                used_percent,
                resets_at,
            })
        })
        .collect()
}

fn percent(value: &Value) -> Option<u8> {
    let number = value.as_f64()?;
    (number.is_finite() && (0.0..=100.0).contains(&number)).then(|| number.round() as u8)
}

fn parse_claude(value: &Value) -> Vec<Window> {
    [("five_hour", 300), ("seven_day", 10_080)]
        .into_iter()
        .filter_map(|(key, minutes)| {
            let entry = value.get(key)?;
            let used_percent = percent(entry.get("utilization")?)?;
            let resets_at = entry
                .get("resets_at")
                .and_then(Value::as_str)
                .and_then(parse_rfc3339_unix_secs);
            Some(Window {
                label: None,
                minutes,
                used_percent,
                resets_at,
            })
        })
        .collect()
}

fn parse_codex(value: &Value) -> Vec<Window> {
    ["primary_window", "secondary_window"]
        .into_iter()
        .filter_map(|key| {
            let entry = value.get("rate_limit")?.get(key)?;
            let used_percent = percent(entry.get("used_percent")?)?;
            let minutes = entry.get("limit_window_seconds")?.as_i64()? / 60;
            let resets_at = entry.get("reset_at").and_then(Value::as_i64);
            Some(Window {
                label: None,
                minutes,
                used_percent,
                resets_at,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn claude_token_is_refreshed_only_when_expired_or_nearly_so() {
        let at = |expires_at: i64| json!({"claudeAiOauth": {"expiresAt": expires_at}});
        assert!(claude_token_expired(&at(1_000), 2_000));
        assert!(claude_token_expired(&at(2_000 + 30_000), 2_000));
        assert!(!claude_token_expired(&at(2_000 + 120_000), 2_000));
        assert!(!claude_token_expired(&json!({"claudeAiOauth": {}}), 2_000));
    }

    #[test]
    fn claude_refresh_replaces_tokens_and_keeps_every_other_field() {
        let stored = json!({
            "claudeAiOauth": {
                "accessToken": "old-access",
                "refreshToken": "old-refresh",
                "expiresAt": 1,
                "scopes": ["user:inference"],
                "subscriptionType": "pro"
            },
            "other": true
        });
        let rotated = json!({"access_token": "new-access", "refresh_token": "new-refresh", "expires_in": 3600});
        let updated = apply_claude_refresh(&stored, &rotated, 10_000);
        assert_eq!(
            updated,
            Some(json!({
                "claudeAiOauth": {
                    "accessToken": "new-access",
                    "refreshToken": "new-refresh",
                    "expiresAt": 10_000 + 3_600_000,
                    "scopes": ["user:inference"],
                    "subscriptionType": "pro"
                },
                "other": true
            }))
        );

        let kept = json!({"access_token": "new-access", "expires_in": 60});
        let updated = apply_claude_refresh(&stored, &kept, 0);
        assert_eq!(
            updated
                .as_ref()
                .and_then(|value| value.pointer("/claudeAiOauth/refreshToken")),
            Some(&json!("old-refresh"))
        );

        assert_eq!(
            apply_claude_refresh(&stored, &json!({"expires_in": 60}), 0),
            None
        );
        assert_eq!(
            apply_claude_refresh(&json!({}), &kept, 0),
            None,
            "nothing to update without the claudeAiOauth object"
        );
    }

    #[test]
    fn claude_native_console_and_desktop_images_are_distinguished_without_path_guesses()
    -> anyhow::Result<()> {
        let path = env::temp_dir().join(format!("navalia-claude-pe-{}.exe", std::process::id()));
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
            }
        }
        let file = Fixture(path);
        let mut image = vec![0u8; 64 + 94];
        image[..2].copy_from_slice(b"MZ");
        image[60..64].copy_from_slice(&64u32.to_le_bytes());
        image[64..68].copy_from_slice(b"PE\0\0");
        for (subsystem, console) in [(2u16, false), (3, true)] {
            image[156..158].copy_from_slice(&subsystem.to_le_bytes());
            fs::write(&file.0, &image)?;
            assert_eq!(console_image(&file.0), Some(console));
        }
        fs::write(&file.0, b"MZ")?;
        assert_eq!(console_image(&file.0), None);
        Ok(())
    }

    #[test]
    fn claude_real_quota_preserves_zero_and_reset_times() {
        let windows = parse_claude(&json!({
            "five_hour": {"utilization":0.0,"resets_at":"2026-11-23T03:00:00Z"},
            "seven_day": {"utilization":32.0,"resets_at":"2026-11-29T03:00:00Z"}
        }));
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].used_percent, 0);
        assert!(windows[0].resets_at.is_some());
    }

    #[test]
    fn opencode_go_reads_official_absolute_resets_and_rejects_overflowing_legacy_dates() {
        let windows = parse_opencode(&json!({"usage": {
            "rolling": {"percent": 15, "resetsAt": "2026-11-20T22:00:00Z"},
            "weekly": {"percent": 35, "resets_at": "2026-11-23T00:00:00Z"},
            "monthly": {"percent": 50, "resetInSec": i64::MAX}
        }}));
        assert_eq!(windows.len(), 3);
        assert_eq!(
            windows[0].resets_at,
            parse_rfc3339_unix_secs("2026-11-20T22:00:00Z")
        );
        assert!(windows[1].resets_at.is_some());
        assert!(windows[2].resets_at.is_none());
    }

    #[test]
    fn opencode_only_shows_measured_go_quotas_for_a_running_client() {
        let mut snapshot = Snapshot::default();
        let mut active = ActiveProviders::default();
        active.0[Provider::OpenCode as usize] = true;
        active.0[Provider::Claude as usize] = true;
        assert!(
            !snapshot
                .visible_providers(active, true)
                .has(Provider::OpenCode)
        );
        assert!(
            snapshot
                .visible_providers(active, true)
                .has(Provider::Claude)
        );
        // When explicitly enabled (not filtering by running apps), it stays visible.
        assert!(
            snapshot
                .visible_providers(active, false)
                .has(Provider::OpenCode)
        );
        snapshot.providers[Provider::OpenCode as usize] = ready(parse_opencode(&json!({"usage": {
            "rolling": {"percent": 15}, "weekly": {"percent": 35}, "monthly": {"percent": 50}
        }})));
        assert!(
            snapshot
                .visible_providers(active, true)
                .has(Provider::OpenCode)
        );
        assert_eq!(Provider::OpenCode.name(), "OpenCode Go");
        assert_eq!(snapshot.get(Provider::OpenCode).compact_text(), "85%");
        assert_eq!(snapshot.get(Provider::OpenCode).windows.len(), 3);
        active.0[Provider::OpenCode as usize] = false;
        assert!(
            !snapshot
                .visible_providers(active, true)
                .has(Provider::OpenCode)
        );
    }

    #[test]
    fn opencode_missing_or_invalid_windows_never_become_a_quota() {
        for value in [
            json!({"balance": 20}),
            json!({"usage": {}}),
            json!({"usage": {"rolling": {"percent": null}}}),
            json!({"usage": {"rolling": {"percent": -1}}}),
            json!({"usage": {"rolling": {"percent": 150}}}),
        ] {
            assert!(parse_opencode(&value).is_empty());
        }
        let zero = parse_opencode(&json!({"usage": {"rolling": {"percent": 0}}}));
        assert_eq!(zero.len(), 1);
        assert_eq!(zero[0].used_percent, 0);
    }

    #[test]
    fn opencode_failed_refresh_keeps_measured_quotas_stale_but_logout_clears_them() {
        let mut previous = ready(parse_opencode(
            &json!({"usage": {"rolling": {"percent": 42}}}),
        ));
        let fetched_at = previous.fetched_at;
        merge(&mut previous, unavailable());
        assert!(previous.state == State::Unavailable);
        assert_eq!(previous.compact_text(), "58%");
        assert_eq!(previous.fetched_at, fetched_at);
        merge(&mut previous, sign_in());
        assert!(previous.windows.is_empty());
    }

    #[test]
    fn claude_missing_window_does_not_become_zero() {
        let windows = parse_claude(
            &json!({"five_hour": null, "seven_day": {"utilization": 24.6, "resets_at": "2026-11-16T13:00:00Z"}}),
        );
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].used_percent, 25);
    }

    #[test]
    fn codex_weekly_only_primary_keeps_its_duration() {
        let windows = parse_codex(
            &json!({"rate_limit": {"primary_window": {"used_percent": 61, "limit_window_seconds": 604800, "reset_at": 1794834000}, "secondary_window": null}}),
        );
        assert_eq!(windows[0].title(), "7 d");
    }

    #[test]
    fn invalid_percentage_is_ignored() {
        let windows = parse_codex(
            &json!({"rate_limit": {"primary_window": {"used_percent": 143, "limit_window_seconds": 18000}}}),
        );
        assert!(windows.is_empty());
    }

    #[test]
    fn local_codex_weekly_window_is_classified_by_duration() {
        let windows = parse_local_codex(
            &json!({"primary": {"used_percent": 33, "window_minutes": 10080, "resets_at": 1794834000}}),
        );
        assert_eq!(windows[0].title(), "7 d");
    }

    #[test]
    fn opencode_ignores_unmeasured_lanes() {
        let windows = parse_opencode(&json!({"usage": {
            "rolling": {"percent": 19, "resetInSec": 1200},
            "weekly": {"resetInSec": 6000},
            "monthly": {"percent": 33}
        }}));
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].title(), "5 h");
        assert!(windows[0].resets_at.is_some());
        assert_eq!(windows[1].title(), "30 d");
    }

    #[test]
    fn opencode_go_credentials_ignore_saved_zen_keys() {
        let auth = json!({
            "opencode-go": {"type": "api", "key": "go-fixture"},
            "opencode": {"type": "api", "key": "zen-fixture"}
        });
        assert_eq!(opencode_key(None, Some(&auth)), Some("go-fixture"));
        assert_eq!(
            opencode_key(Some("explicit-fixture"), Some(&auth)),
            Some("explicit-fixture")
        );
        assert_eq!(opencode_key(Some("  "), Some(&auth)), Some("go-fixture"));
    }

    #[test]
    fn opencode_never_reuses_oauth_dummy_keys_or_another_providers_credentials() {
        let auth = json!({
            "opencode-go": {"type": "oauth", "key": "wrong-type", "access": "oauth-fixture"},
            "opencode": {"type": "api", "key": "opencode-oauth-dummy-key"},
            "openai": {"type": "api", "key": "unrelated-fixture"}
        });
        assert_eq!(opencode_key(None, Some(&auth)), None);
        assert_eq!(opencode_key(Some("invalid\r\nheader"), Some(&auth)), None);
        let legacy = json!({"opencode": {"type": "api", "key": " legacy-fixture "}});
        assert_eq!(opencode_key(None, Some(&legacy)), None);
    }

    #[test]
    fn opencode_reads_native_windows_xdg_storage_without_changing_environment() -> anyhow::Result<()>
    {
        let root = env::temp_dir().join(format!(
            "navalia-opencode-auth-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        // This test owns only this newly created temporary directory.
        fs::create_dir(&root)?;
        let result = (|| -> anyhow::Result<()> {
            let data = root.join("custom-data");
            let home = root.join("home");
            let path = opencode_auth_path(Some(&data), Some(&home))
                .ok_or_else(|| anyhow::anyhow!("missing fixture path"))?;
            fs::create_dir_all(
                path.parent()
                    .ok_or_else(|| anyhow::anyhow!("missing fixture parent"))?,
            )?;
            let original = br#"{"opencode-go":{"type":"api","key":"saved-go-fixture"}}"#;
            fs::write(&path, original)?;
            assert_eq!(
                opencode_token(None, Some(&data), Some(&home)).as_deref(),
                Some("saved-go-fixture")
            );
            assert_eq!(fs::read(&path)?, original);
            let default_path = home.join(".local/share/opencode/auth.json");
            assert_eq!(
                opencode_auth_path(None, Some(&home)),
                Some(default_path.clone())
            );
            fs::create_dir_all(
                default_path
                    .parent()
                    .ok_or_else(|| anyhow::anyhow!("missing default parent"))?,
            )?;
            fs::write(
                &default_path,
                br#"{"opencode":{"type":"api","key":"other-account-fixture"}}"#,
            )?;
            assert!(opencode_token(None, None, Some(&home)).is_none());
            fs::write(
                &default_path,
                br#"{"opencode-go":{"type":"api","key":"other-go-account-fixture"}}"#,
            )?;
            assert_eq!(
                opencode_token(None, None, Some(&home)).as_deref(),
                Some("other-go-account-fixture")
            );
            // A missing explicit account must not fall back to another directory.
            assert!(opencode_token(None, Some(&root.join("missing")), Some(&home)).is_none());
            assert!(opencode_auth_path(Some(Path::new("relative-store")), Some(&home)).is_none());
            // An explicitly configured environment key works without HOME.
            assert_eq!(
                opencode_token(Some("env-fixture"), None, None).as_deref(),
                Some("env-fixture")
            );
            Ok(())
        })();
        fs::remove_dir_all(&root)?;
        result
    }

    #[test]
    fn antigravity_only_reports_measured_gemini_buckets() {
        let windows = parse_antigravity(&json!({"response": {"groups": [
            {"displayName": "Gemini Models", "buckets": [
                {"bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": 0.75, "resetTime": "2026-11-20T00:00:00Z"},
                {"bucketId": "gemini-5h", "window": "5h", "remaining": {"remainingFraction": 0.2, "resetTime": "2026-11-15T20:00:00Z"}},
                {"bucketId": "gemini-missing", "window": "5h"}
            ]},
            {"displayName": "Claude and GPT models", "buckets": [
                {"bucketId": "3p-5h", "window": "5h", "remainingFraction": 0.1}
            ]}
        ]}}));
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].title(), "5 h");
        assert_eq!(windows[0].used_percent, 80);
        assert_eq!(windows[1].title(), "7 d");
        assert_eq!(windows[1].used_percent, 25);
    }

    #[test]
    fn antigravity_ide_uses_model_quota_without_inventing_cadence() {
        let windows = parse_antigravity_legacy(&json!({"userStatus": {
            "cascadeModelConfigData": {"clientModelConfigs": [
                {"label": "Gemini 3 Pro (High)", "quotaInfo": {"remainingFraction": 0.4, "resetTime": "2026-11-16T02:00:00Z"}},
                {"label": "Gemini 3 Flash", "quotaInfo": {"remainingFraction": 0.9}},
                {"label": "Claude Sonnet", "quotaInfo": {"remainingFraction": 0.1}},
                {"label": "Gemini 3 Flash Lite", "quotaInfo": {"remainingFraction": 0.05}}
            ]}
        }}));
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].title(), "Pro");
        assert_eq!(windows[0].used_percent, 60);
        assert_eq!(windows[1].title(), "Flash");
        assert_eq!(windows[1].used_percent, 10);
    }

    #[test]
    fn gemini_cli_keeps_pro_and_flash_distinct() {
        let windows = parse_gemini(&json!({"buckets": [
            {"modelId": "gemini-3-pro", "remainingFraction": 0.4, "resetTime": "2026-11-16T00:00:00Z"},
            {"modelId": "gemini-3-flash", "remainingFraction": 0.9},
            {"modelId": "gemini-3-flash-lite", "remainingFraction": 0.1}
        ]}));
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].title(), "Pro");
        assert_eq!(windows[0].used_percent, 60);
        assert_eq!(windows[1].title(), "Flash");
        assert_eq!(windows[1].used_percent, 10);
    }

    #[test]
    fn zai_coding_plan_parses_real_sample_fixture_with_five_hour_and_weekly_windows() {
        let fixture = json!({
            "code": 200,
            "msg": "Operation successful",
            "success": true,
            "data": {
                "level": "max",
                "limits": [
                    { "type": "TOKENS_LIMIT", "unit": 3, "number": 5, "percentage": 10, "nextResetTime": 1795286560510_i64 },
                    { "type": "TOKENS_LIMIT", "unit": 6, "number": 1, "percentage": 38, "nextResetTime": 1795744817983_i64 },
                    { "type": "TIME_LIMIT", "unit": 5, "number": 1, "usage": 4000, "currentValue": 0, "remaining": 4000,
                      "percentage": 0, "nextResetTime": 1797818417999_i64,
                      "usageDetails": [ {"modelCode":"search-prime","usage":0}, {"modelCode":"web-reader","usage":0}, {"modelCode":"zread","usage":0} ] }
                ]
            }
        });
        let windows = parse_zai(&fixture);
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].title(), "5 h");
        assert_eq!(windows[0].used_percent, 10);
        assert_eq!(windows[0].resets_at, Some(1_795_286_560));
        assert_eq!(windows[1].title(), "7 d");
        assert_eq!(windows[1].used_percent, 38);
        assert_eq!(windows[1].resets_at, Some(1_795_744_817));
    }

    #[test]
    fn zai_handles_missing_windows_unknown_types_and_unsuccessful_envelope() {
        let unsucc = json!({
            "code": 200,
            "msg": "failed",
            "success": false,
            "data": { "limits": [{ "type": "TOKENS_LIMIT", "unit": 3, "number": 5, "percentage": 10, "nextResetTime": 1795286560510_i64 }] }
        });
        assert!(parse_zai(&unsucc).is_empty());

        let err_code = json!({
            "code": 500,
            "msg": "error",
            "success": true,
            "data": { "limits": [{ "type": "TOKENS_LIMIT", "unit": 3, "number": 5, "percentage": 10, "nextResetTime": 1795286560510_i64 }] }
        });
        assert!(parse_zai(&err_code).is_empty());

        let unknown = json!({
            "code": 200,
            "success": true,
            "data": {
                "limits": [
                    { "type": "CREDIT_LIMIT", "unit": 3, "number": 5, "percentage": 50 },
                    { "type": "TOKENS_LIMIT", "unit": 99, "number": 1, "percentage": 25 },
                    { "type": "TOKENS_LIMIT", "unit": 3, "number": 99, "percentage": 75 },
                    { "type": "UNKNOWN_LIMIT", "unit": 6, "number": 1, "percentage": 30 }
                ]
            }
        });
        assert!(parse_zai(&unknown).is_empty());

        assert!(parse_zai(&json!({"code": 200, "success": true, "data": {}})).is_empty());
        assert!(
            parse_zai(&json!({"code": 200, "success": true, "data": {"limits": null}})).is_empty()
        );

        let single = json!({
            "code": 200,
            "success": true,
            "data": {
                "limits": [
                    { "type": "TOKENS_LIMIT", "unit": 3, "number": 5, "percentage": 42 }
                ]
            }
        });
        let single_windows = parse_zai(&single);
        assert_eq!(single_windows.len(), 1);
        assert_eq!(single_windows[0].title(), "5 h");
        assert_eq!(single_windows[0].used_percent, 42);
        assert!(single_windows[0].resets_at.is_none());
    }

    #[test]
    fn zai_clamps_percentage_and_computes_fallback_from_usage_details() {
        let invalid = json!({
            "code": 200,
            "success": true,
            "data": {
                "limits": [
                    { "type": "TOKENS_LIMIT", "unit": 3, "number": 5, "percentage": 150 },
                    { "type": "TOKENS_LIMIT", "unit": 6, "number": 1, "percentage": -5 }
                ]
            }
        });
        assert!(parse_zai(&invalid).is_empty());

        let fallback = json!({
            "code": 200,
            "success": true,
            "data": {
                "limits": [
                    { "type": "TOKENS_LIMIT", "unit": 3, "number": 5, "currentValue": 250, "remaining": 750 }
                ]
            }
        });
        let windows = parse_zai(&fallback);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].used_percent, 25);
    }

    #[test]
    fn zai_only_shows_measured_quotas_for_a_running_client() {
        let mut snapshot = Snapshot::default();
        let mut active = ActiveProviders::default();
        active.0[Provider::Zai as usize] = true;
        assert!(!snapshot.visible_providers(active, true).has(Provider::Zai));

        snapshot.providers[Provider::Zai as usize] = ready(vec![Window {
            label: None,
            minutes: 300,
            used_percent: 15,
            resets_at: None,
        }]);
        assert!(snapshot.visible_providers(active, true).has(Provider::Zai));
        assert_eq!(Provider::Zai.name(), "Z.ai GLM");
        assert_eq!(snapshot.get(Provider::Zai).compact_text(), "85%");

        active.0[Provider::Zai as usize] = false;
        assert!(!snapshot.visible_providers(active, true).has(Provider::Zai));
    }

    #[test]
    fn rfc3339_parser_handles_leap_day_fractional_seconds_and_offsets() {
        let base = parse_rfc3339_unix_secs("2024-02-29T23:59:30Z");
        assert_eq!(parse_rfc3339_unix_secs("2024-02-29T23:59:30.987Z"), base);
        assert_eq!(parse_rfc3339_unix_secs("2024-03-01T02:59:30+03:00"), base);
        assert_eq!(parse_rfc3339_unix_secs("2024-02-29T18:59:30-05:00"), base);
        assert_eq!(parse_rfc3339_unix_secs("2023-02-29T00:00:00Z"), None);
        assert_eq!(parse_rfc3339_unix_secs("not-a-timestamp"), None);
    }

    #[test]
    fn five_hour_left_percent_and_exhausted_countdown_format_cleanly() -> anyhow::Result<()> {
        let ts = |value: &str| {
            parse_rfc3339_unix_secs(value)
                .ok_or_else(|| anyhow::anyhow!("invalid RFC3339 timestamp: {value}"))
        };
        let now = ts("2026-11-26T17:00:00Z")?;
        let usage = ready(vec![
            Window {
                label: None,
                minutes: 10_080,
                used_percent: 20,
                resets_at: None,
            },
            Window {
                label: None,
                minutes: 300,
                used_percent: 100,
                resets_at: Some(ts("2026-11-26T19:35:00Z")?),
            },
        ]);
        assert_eq!(usage.five_hour_window().map(|w| w.minutes), Some(300));
        assert_eq!(usage.compact_text_at(now), "2h35m");

        let exact_hours = ready(vec![Window {
            label: None,
            minutes: 300,
            used_percent: 100,
            resets_at: Some(ts("2026-11-26T19:00:00Z")?),
        }]);
        assert_eq!(exact_hours.compact_text_at(now), "2h");

        let mins_only = ready(vec![Window {
            label: None,
            minutes: 300,
            used_percent: 100,
            resets_at: Some(ts("2026-11-26T17:42:00Z")?),
        }]);
        assert_eq!(mins_only.compact_text_at(now), "42m");

        let past_reset = ready(vec![Window {
            label: None,
            minutes: 300,
            used_percent: 100,
            resets_at: Some(ts("2026-11-26T16:59:00Z")?),
        }]);
        assert_eq!(past_reset.compact_text_at(now), "0%");

        let remaining = ready(vec![Window {
            label: None,
            minutes: 300,
            used_percent: 27,
            resets_at: Some(ts("2026-11-26T19:35:00Z")?),
        }]);
        assert_eq!(remaining.compact_text_at(now), "73%");
        assert_eq!(
            ActiveProviders::from_cli_arg("claude,antigravity,zai").to_cli_arg(),
            "claude,antigravity,zai"
        );
        Ok(())
    }

    #[test]
    fn zai_key_extraction_and_file_parsing() -> anyhow::Result<()> {
        let auth = json!({
            "zai-coding-plan": { "type": "api", "key": "test-key-1" },
            "opencode-go": { "type": "api", "key": "go-key" }
        });
        assert_eq!(zai_key(None, Some(&auth)), Some("test-key-1"));
        assert_eq!(
            zai_key(Some("env-override"), Some(&auth)),
            Some("env-override")
        );
        assert_eq!(zai_key(Some("  "), Some(&auth)), Some("test-key-1"));

        let legacy_auth = json!({
            "zai": { "type": "api", "key": "test-key-2" }
        });
        assert_eq!(zai_key(None, Some(&legacy_auth)), Some("test-key-2"));

        let dummy = json!({
            "zai-coding-plan": { "type": "api", "key": "opencode-oauth-dummy-key" }
        });
        assert_eq!(zai_key(None, Some(&dummy)), None);

        let root = env::temp_dir().join(format!(
            "navalia-zai-auth-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        fs::create_dir(&root)?;
        let result = (|| -> anyhow::Result<()> {
            let home = root.join("home");
            let default_path = home.join(".local/share/opencode/auth.json");
            fs::create_dir_all(
                default_path
                    .parent()
                    .ok_or_else(|| anyhow::anyhow!("missing default parent"))?,
            )?;
            let original = br#"{"zai-coding-plan":{"type":"api","key":"test-file-key"}}"#;
            fs::write(&default_path, original)?;
            assert_eq!(
                zai_token(None, None, Some(&home)).as_deref(),
                Some("test-file-key")
            );
            Ok(())
        })();
        fs::remove_dir_all(&root)?;
        result
    }
}
