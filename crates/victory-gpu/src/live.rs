//! A local file bridge for a diagnostics build.
use std::fs;
use std::io::Read;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::Duration;

pub(crate) mod measure;

#[derive(Debug, PartialEq)]
enum Command {
    Status,
    Capture,
    Targets(i32),
    Ambient(Option<f32>),
    Texture(Option<u64>),
    Watch(Option<u64>),
    Measure,
    Reset,
}

fn parse(input: &str) -> Result<Command, &'static str> {
    let mut words = input.trim_start_matches('\u{feff}').split_whitespace();
    let command = words.next();
    let value = words.next();
    if words.next().is_some() {
        return Err("unexpected arguments");
    }
    match (command, value) {
        (Some("status"), None) => Ok(Command::Status),
        (Some("reset"), None) => Ok(Command::Reset),
        (Some("capture"), None) => Ok(Command::Capture),
        (Some("measure"), None) => Ok(Command::Measure),
        (Some("targets"), None) => Ok(Command::Targets(0)),
        (Some("targets"), Some(value)) => value.strip_prefix("format-")
            .and_then(|n| n.parse::<i32>().ok()).filter(|&n| n > 0)
            .map(Command::Targets).ok_or("targets accepts format-N"),
        (Some("ambient"), Some("default")) => Ok(Command::Ambient(None)),
        (Some("ambient"), Some(value)) => value.parse::<f32>().ok()
            .filter(|v| (0.0..=1.0).contains(v))
            .map(|v| Command::Ambient(Some(v))).ok_or("ambient requires 0..1 or default"),
        (Some("texture-ms"), Some("default")) => Ok(Command::Texture(None)),
        (Some("texture-ms"), Some(value)) => value.parse::<u64>().ok()
            .filter(|v| (1..=250).contains(v))
            .map(|v| Command::Texture(Some(v))).ok_or("texture-ms requires 1..250 or default"),
        (Some("watch"), Some("off")) => Ok(Command::Watch(None)),
        (Some("watch"), Some(value)) => value.parse::<u64>().ok()
            .filter(|v| (1..=30).contains(v))
            .map(|v| Command::Watch(Some(v))).ok_or("watch requires 1..30 seconds or off"),
        _ => Err("unknown command or missing argument"),
    }
}

struct Control {
    directory: PathBuf,
    requests: Mutex<mpsc::Receiver<(String, Command)>>,
    replies: mpsc::Sender<Reply>,
}

struct Reply {
    id: String,
    frame: u64,
    ok: bool,
    message: String,
    report: Option<measure::Report>,
}

static CONTROL: OnceLock<Option<Control>> = OnceLock::new();
static FRAME: AtomicU64 = AtomicU64::new(0);
static TARGET_FORMAT: AtomicU32 = AtomicU32::new(u32::MAX);
static AMBIENT: AtomicU32 = AtomicU32::new(u32::MAX);
static TEXTURE: AtomicU64 = AtomicU64::new(0);
static WATCH_UNTIL: AtomicU64 = AtomicU64::new(0);
static REQUEST: Mutex<Option<String>> = Mutex::new(None);

pub(crate) fn ambient() -> Option<f32> {
    let bits = AMBIENT.load(Ordering::Relaxed);
    (bits != u32::MAX).then(|| f32::from_bits(bits))
}

pub(crate) fn texture_ms() -> Option<u64> {
    let value = TEXTURE.load(Ordering::Relaxed);
    (value != 0).then_some(value)
}

pub(crate) fn watching() -> bool {
    let until = WATCH_UNTIL.load(Ordering::Relaxed);
    until != 0 && crate::host::now_ms() < until
}

pub(crate) fn watch_directory() -> Option<&'static PathBuf> {
    Some(&CONTROL.get()?.as_ref()?.directory)
}

pub(crate) fn capturing(frame: u64) -> bool {
    frame != 0 && FRAME.load(Ordering::Acquire) == frame
}

pub(crate) fn targets(frame: u64) -> Option<i32> {
    if !capturing(frame) {
        return None;
    }
    let format = TARGET_FORMAT.load(Ordering::Relaxed);
    (format != u32::MAX).then_some(format as i32)
}

pub(crate) fn directory(frame: u64) -> Option<&'static PathBuf> {
    if !capturing(frame) {
        return None;
    }
    Some(&CONTROL.get()?.as_ref()?.directory)
}

fn status() -> String {
    let ambient = ambient().map_or_else(|| "default".into(), |v| v.to_string());
    let texture = texture_ms().map_or_else(|| "default".into(), |v| v.to_string());
    format!(
        "ambient={ambient} texture-ms={texture} substitute-light={} rt-builder={} async-submit={} capture-frame={} watch={} measuring={}",
        crate::ambient::on(), crate::pipeline::builder_runs(), crate::queue::line_on(),
        FRAME.load(Ordering::Acquire),
        watching(),
        measure::active(),
    )
}

fn reply(path: &Path, id: &str, frame: u64, ok: bool, message: &str) {
    let temp = path.join(format!("reply-{id}.tmp"));
    // The ID and messages are controlled ASCII or numeric text.
    let json = format!("{{\"id\":\"{id}\",\"ok\":{ok},\"frame\":{frame},\"message\":\"{message}\"}}\n");
    if let Err(error) = fs::write(&temp, json)
        .and_then(|()| fs::rename(temp, path.join(format!("reply-{id}.json"))))
    {
        tracing::warn!(%error, "could not publish live reply");
    }
}

fn read(path: &Path) -> Result<Command, &'static str> {
    let mut text = String::new();
    fs::File::open(path).and_then(|file| file.take(4097).read_to_string(&mut text))
        .map_err(|_| "unreadable UTF-8 command")?;
    if text.len() > 4096 {
        return Err("command exceeds 4096 bytes");
    }
    parse(&text)
}

fn start() -> Option<Control> {
    let path = PathBuf::from(std::env::var_os("VICTORY_LIVE_DIR")?);
    if !path.is_absolute() {
        tracing::warn!("VICTORY_LIVE_DIR must be absolute");
        return None;
    }
    fs::create_dir_all(&path).ok()?;
    let lock = fs::OpenOptions::new().write(true).create(true).truncate(false).share_mode(0)
        .open(path.join("renderer.lock")).ok()?;
    let (send, requests) = mpsc::sync_channel(32);
    let (replies, receive) = mpsc::channel::<Reply>();
    let directory = path.clone();
    std::thread::Builder::new().name("victory-live".into()).spawn(move || {
        let _lock = lock;
        loop {
            for mut answer in receive.try_iter() {
                if let Some(report) = answer.report.take() {
                    match report.save(&path, &answer.id) {
                        Ok(message) => answer.message = message,
                        Err(error) => {
                            tracing::warn!(%error, "could not publish frame measurement");
                            answer.ok = false;
                            answer.message = "measurement could not be saved".into();
                        }
                    }
                }
                reply(&path, &answer.id, answer.frame, answer.ok, &answer.message);
            }
            if let Ok(entries) = fs::read_dir(&path) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let Some(id) = name.to_str().and_then(|n| n.strip_prefix("request-"))
                        .and_then(|n| n.strip_suffix(".txt")) else { continue };
                    if id.is_empty() || id.len() > 64
                        || !id.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
                        || !entry.file_type().is_ok_and(|t| t.is_file())
                    {
                        continue;
                    }
                    let claimed = path.join(format!("received-{id}.txt"));
                    if fs::rename(entry.path(), &claimed).is_err() {
                        continue;
                    }
                    let frame = crate::queue::presented();
                    match read(&claimed) {
                        Ok(Command::Status) => reply(&path, id, frame, true, &status()),
                        Ok(command) => match send.try_send((id.to_owned(), command)) {
                            Ok(()) => {}
                            Err(mpsc::TrySendError::Full(_)) => reply(&path, id, frame, false, "command queue full"),
                            Err(mpsc::TrySendError::Disconnected(_)) => return,
                        },
                        Err(error) => reply(&path, id, frame, false, error),
                    }
                    let _ = fs::remove_file(claimed);
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }).ok()?;
    tracing::info!(path = %directory.display(), "live renderer control ready");
    Some(Control { directory, requests: Mutex::new(requests), replies })
}

/// Before advancing the title's frame counter, schedule capture for the
/// recording interval that begins just after this present.
pub(crate) fn boundary(next: u64) {
    let Some(control) = CONTROL.get_or_init(start) else { return };
    let requests = control.requests.lock().unwrap_or_else(|e| e.into_inner());
    for (id, command) in requests.try_iter().take(16) {
        if measure::active() && command != Command::Reset {
            let _ = control.replies.send(Reply {
                id, frame: next - 1, ok: false, message: "measurement in progress".into(), report: None,
            });
            continue;
        }
        let mut ok = true;
        let mut failure = "capture already pending";
        match command {
            Command::Capture | Command::Targets(_) => {
                let mut active = REQUEST.lock().unwrap_or_else(|e| e.into_inner());
                if active.is_none() {
                    *active = Some(id);
                    let format = match command {
                        Command::Targets(format) => format as u32,
                        _ => u32::MAX,
                    };
                    TARGET_FORMAT.store(format, Ordering::Relaxed);
                    FRAME.store(next, Ordering::Release);
                    continue;
                }
                ok = false;
            }
            Command::Measure => {
                if FRAME.load(Ordering::Acquire) == 0 && !crate::popwatch::on()
                    && std::env::var_os("VICTORY_RECORD").is_none()
                    && std::env::var_os("VICTORY_AB").is_none()
                {
                    measure::begin(id, next);
                    continue;
                }
                ok = false;
                failure = "capture or automated A/B is enabled";
            }
            Command::Ambient(level) => AMBIENT.store(level.map_or(u32::MAX, f32::to_bits), Ordering::Relaxed),
            Command::Texture(ms) => TEXTURE.store(ms.unwrap_or(0), Ordering::Relaxed),
            Command::Watch(seconds) => WATCH_UNTIL.store(
                seconds.map_or(0, |s| crate::host::now_ms().saturating_add(s * 1000)),
                Ordering::Relaxed,
            ),
            Command::Reset => {
                measure::cancel(next - 1);
                AMBIENT.store(u32::MAX, Ordering::Relaxed);
                TEXTURE.store(0, Ordering::Relaxed);
                WATCH_UNTIL.store(0, Ordering::Relaxed);
            }
            Command::Status => {}
        }
        let message = if ok { status() } else { failure.into() };
        let _ = control.replies.send(Reply { id, frame: next - 1, ok, message, report: None });
    }
}

pub(crate) fn finish(frame: u64) {
    let Some(directory) = directory(frame) else { return };
    let mut active = REQUEST.lock().unwrap_or_else(|e| e.into_inner());
    if !capturing(frame) {
        return;
    }
    let Some(id) = active.take() else { return };
    let ok = directory.join(format!("frame-{frame}.png")).is_file();
    FRAME.store(0, Ordering::Release);
    if let Some(Some(control)) = CONTROL.get() {
        let message = if ok { "PNG saved" } else { "presented PNG unavailable" }.into();
        let _ = control.replies.send(Reply { id, frame, ok, message, report: None });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_accepts_only_bounded_controls() {
        assert_eq!(parse("targets format-27"), Ok(Command::Targets(27)));
        assert_eq!(parse("ambient 0.4"), Ok(Command::Ambient(Some(0.4))));
        assert_eq!(parse("texture-ms default"), Ok(Command::Texture(None)));
        assert_eq!(parse("watch 8"), Ok(Command::Watch(Some(8))));
        assert_eq!(parse("measure"), Ok(Command::Measure));
        for invalid in ["targets format-0", "ambient NaN", "texture-ms 251", "capture extra", "watch 31"] {
            assert!(parse(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn file_protocol_applies_commands_at_the_boundary_and_saves_a_capture() {
        const WORKER: &str = "VICTORY_LIVE_TEST_WORKER";
        if std::env::var_os(WORKER).is_none() {
            let directory = tempfile::tempdir().unwrap();
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "live::tests::file_protocol_applies_commands_at_the_boundary_and_saves_a_capture"])
                .env(WORKER, "1")
                .env("VICTORY_LIVE_DIR", directory.path())
                .status().unwrap();
            assert!(result.success());
            return;
        }
        let path = PathBuf::from(std::env::var_os("VICTORY_LIVE_DIR").unwrap());
        let submit = |id: &str, command: &str| {
            let temp = path.join(format!("request-{id}.tmp"));
            fs::write(&temp, command).unwrap();
            fs::rename(temp, path.join(format!("request-{id}.txt"))).unwrap();
        };
        fn wait(mut done: impl FnMut() -> bool) {
            let start = std::time::Instant::now();
            while !done() {
                assert!(start.elapsed() < Duration::from_secs(5), "bridge command timed out");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        boundary(2);
        let request = |id: &'static str, command: &str| {
            submit(id, command);
            let reply_path = path.join(format!("reply-{id}.json"));
            wait(|| {
                boundary(2);
                reply_path.is_file()
            });
            fs::read_to_string(reply_path).unwrap()
        };
        assert!(request("ambient", "ambient 0.4").contains("ambient=0.4"));
        assert_eq!(ambient(), Some(0.4));
        assert!(request("watch", "watch 8").contains("watch=true"));
        assert!(request("reset", "reset").contains("ambient=default"));
        assert_eq!(ambient(), None);
        assert!(!watching());
        submit("sample", "targets format-27");
        wait(|| {
            boundary(2);
            targets(2) == Some(27)
        });
        crate::capture::save(2, 2, 2, 8, false, &[0; 16]);
        finish(2);
        let captured = path.join("reply-sample.json");
        wait(|| captured.is_file());
        assert!(fs::read_to_string(captured).unwrap().contains("\"ok\":true"));
        assert!(path.join("frame-2.png").is_file());
        assert!(!capturing(2));
    }
}
