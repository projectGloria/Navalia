//! Icons that windows change while they run, read away from the UI thread:
//! a window may take long to answer, and each comparison reads icon files.

use std::{
    sync::{
        Arc,
        atomic::{AtomicIsize, Ordering},
        mpsc::{Receiver, Sender, channel},
    },
    thread,
};

use anyhow::Result;
use navalia_shell::{
    icon_cache::IconCache,
    icons::{LiveIcon, live_icon},
    power,
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
    UI::WindowsAndMessaging::PostMessageW,
};

use crate::assets::ICON_SIZE;

struct Request {
    hwnd: isize,
    app_id: String,
    known: Option<isize>,
}

pub struct Answer {
    pub hwnd: isize,
    pub app_id: String,
    pub icon: LiveIcon,
}

/// One worker, so the answers about a window arrive in the order asked.
pub struct LiveIconReader {
    requests: Sender<Request>,
    answers: Receiver<Answer>,
    window: Arc<AtomicIsize>,
}

impl LiveIconReader {
    /// Posts `message` to `window` after each answer that changes something.
    pub fn new(window: HWND, message: u32) -> Result<Self> {
        let cache = IconCache::default();
        Self::start(window, message, move |request| {
            live_icon(request.hwnd, &request.app_id, request.known, || {
                cache
                    .get(&request.app_id, ICON_SIZE)
                    .ok()
                    .map(|visual| visual.icon)
            })
        })
    }

    fn start(
        window: HWND,
        message: u32,
        read: impl Fn(&Request) -> LiveIcon + Send + 'static,
    ) -> Result<Self> {
        let (requests, incoming) = channel::<Request>();
        let (outgoing, answers) = channel();
        let window = Arc::new(AtomicIsize::new(window.0 as isize));
        let target = Arc::clone(&window);
        thread::Builder::new()
            .name("navalia-live-icons".into())
            .spawn(move || {
                power::set_thread_efficiency(true);
                // SAFETY: This thread owns its COM apartment and balances
                // initialization after all shell interfaces are released.
                let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
                for request in incoming {
                    let icon = read(&request);
                    if matches!(icon, LiveIcon::Unchanged) {
                        continue;
                    }
                    let answer = Answer {
                        hwnd: request.hwnd,
                        app_id: request.app_id,
                        icon,
                    };
                    if outgoing.send(answer).is_err() {
                        break;
                    }
                    let hwnd = target.load(Ordering::Relaxed);
                    if hwnd != 0 {
                        // SAFETY: The notification carries no pointer. Drop clears
                        // the target before the application's windows disappear.
                        unsafe {
                            let _ = PostMessageW(
                                Some(HWND(hwnd as *mut _)),
                                message,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    }
                }
                if com.is_ok() {
                    // SAFETY: Balances successful initialization on this thread.
                    unsafe { CoUninitialize() };
                }
            })?;
        Ok(Self {
            requests,
            answers,
            window,
        })
    }

    /// Asks for the icon of `hwnd`; `known` is the handle last answered for it.
    /// Never waits.
    pub fn ask(&self, hwnd: isize, app_id: &str, known: Option<isize>) {
        let _ = self.requests.send(Request {
            hwnd,
            app_id: app_id.to_owned(),
            known,
        });
    }

    pub fn answers(&self) -> Vec<Answer> {
        self.answers.try_iter().collect()
    }
}

impl Drop for LiveIconReader {
    fn drop(&mut self) {
        // Not joined: a window that does not answer must not hold the UI at
        // shutdown. The closed channel ends the worker.
        self.window.store(0, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn asking_never_waits_and_only_changes_are_answered() -> Result<()> {
        let (release, gate) = channel::<()>();
        let reader = LiveIconReader::start(HWND::default(), 0, move |request| {
            let _ = gate.recv();
            if request.known == Some(request.hwnd) {
                LiveIcon::Unchanged
            } else {
                LiveIcon::Own(request.hwnd)
            }
        })?;
        // The worker is held inside the first window's answer meanwhile.
        for hwnd in 1..=100 {
            reader.ask(hwnd, "app.exe", (hwnd % 2 == 0).then_some(hwnd));
        }
        assert!(reader.answers().is_empty());
        drop(release);
        let mut answered = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while answered.len() < 50 && Instant::now() < deadline {
            answered.extend(reader.answers().into_iter().map(|answer| answer.hwnd));
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(answered, (1..=100).step_by(2).collect::<Vec<_>>());
        Ok(())
    }
}
