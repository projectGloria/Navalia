//! A small log next to the dock's data. The installed dock has no console,
//! so what it writes to stderr is lost; this keeps the rare events that
//! explain a problem afterwards (errors, the dock hiding for a full-screen
//! app, starting). Nothing is written while the dock is idle.

use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
    },
    thread,
    time::Duration,
};

use windows::Win32::{Foundation::SYSTEMTIME, System::SystemInformation::GetLocalTime};

/// Past this size the log becomes `navalia.old.log` and starts again, so
/// it never holds more than twice this.
const LIMIT: u64 = 256 * 1024;
const LINE_LIMIT: usize = 4096;
static STDERR_ONLY: AtomicBool = AtomicBool::new(false);
static WRITER: OnceLock<Option<SyncSender<Message>>> = OnceLock::new();

enum Message {
    Line(SYSTEMTIME, String),
    Flush(mpsc::Sender<()>),
}

/// Keeps simulated failures in tests out of the user's log file.
pub fn stderr_only() {
    STDERR_ONLY.store(true, Ordering::Relaxed);
}

/// Queues diagnostic output. A slow disk or a full queue never holds the UI.
pub fn line(text: &str) {
    let writer = WRITER.get_or_init(|| {
        let (sender, receiver) = mpsc::sync_channel(64);
        thread::Builder::new()
            .name("navalia-log".into())
            .spawn(move || {
                let path = Some(crate::paths::local_file("navalia.log"));
                for message in receiver {
                    match message {
                        Message::Line(now, text) => {
                            eprintln!("navalia: {text}");
                            if let Some(path) = &path
                                && !STDERR_ONLY.load(Ordering::Relaxed)
                            {
                                let _ = write_record(path, now, &text);
                            }
                        }
                        Message::Flush(done) => {
                            let _ = done.send(());
                        }
                    }
                }
            })
            .ok()
            .map(|_| sender)
    });
    if let Some(writer) = writer {
        let end = text.floor_char_boundary(text.len().min(LINE_LIMIT));
        // SAFETY: Read-only clock query; timestamps reflect the event time.
        let now = unsafe { GetLocalTime() };
        let _ = writer.try_send(Message::Line(now, text[..end].to_owned()));
    }
}

/// Best-effort drain at process exit, with a fixed upper bound.
pub fn flush() {
    if let Some(Some(writer)) = WRITER.get() {
        let (done, wait) = mpsc::channel();
        if writer.try_send(Message::Flush(done)).is_ok() {
            let _ = wait.recv_timeout(Duration::from_millis(150));
        }
    }
}

fn write_record(path: &Path, now: SYSTEMTIME, text: &str) -> std::io::Result<()> {
    let record = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03} {text}",
        now.wYear, now.wMonth, now.wDay, now.wHour, now.wMinute, now.wSecond, now.wMilliseconds
    );
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    if fs::metadata(path).is_ok_and(|meta| meta.len() + record.len() as u64 + 1 > LIMIT) {
        let old = path.with_extension("old.log");
        match fs::remove_file(&old) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        fs::rename(path, old)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(file, "{record}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_replaces_the_previous_backup_and_bounds_both_files() -> std::io::Result<()> {
        let folder = std::env::temp_dir().join(format!("navalia-log-test-{}", std::process::id()));
        let path = folder.join("navalia.log");
        let message = "a".repeat(LINE_LIMIT);
        for _ in 0..200 {
            write_record(&path, SYSTEMTIME::default(), &message)?;
        }
        assert!(fs::metadata(&path)?.len() <= LIMIT);
        let old = path.with_extension("old.log");
        assert!(fs::metadata(&old)?.len() <= LIMIT);
        fs::remove_file(path)?;
        fs::remove_file(old)?;
        fs::remove_dir(folder)
    }
}
