//! A fixed window of successful swap-chain presents, without GPU captures.
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

pub(super) const INTERVALS: usize = 120;
pub(crate) type Counters = [u64; 9];
const COLUMNS: &str = "frame\tinterval_us\tdraws\tdropped_no_pipeline\tcopy_us\tcopy_bytes\treadback_us\treadback_bytes\tqueue_idle_us\tprepare_us\tgpu_wait_us";

static ACTIVE: AtomicBool = AtomicBool::new(false);
static WINDOW: Mutex<Option<Window>> = Mutex::new(None);

struct Sample {
    frame: u64,
    at: Instant,
    counters: Counters,
}

struct Row {
    frame: u64,
    us: u128,
    counters: Counters,
}

struct Window {
    id: String,
    first_frame: u64,
    previous: Option<Sample>,
    rows: Vec<Row>,
}

pub(super) struct Report(Vec<Row>);

impl Window {
    fn push(&mut self, sample: Sample) -> Result<bool, &'static str> {
        if let Some(previous) = self.previous.replace(sample) {
            let current = self.previous.as_ref().unwrap();
            if previous.frame.checked_add(1) != Some(current.frame) {
                return Err("non-consecutive presents");
            }
            let mut counters = [0; 9];
            for (i, delta) in counters.iter_mut().enumerate() {
                *delta = current.counters[i].checked_sub(previous.counters[i])
                    .ok_or("render counters reset during measurement")?;
            }
            self.rows.push(Row {
                frame: current.frame,
                us: current.at.duration_since(previous.at).as_micros(),
                counters,
            });
        }
        Ok(self.rows.len() == INTERVALS)
    }
}

impl Report {
    pub(super) fn save(&self, path: &Path, id: &str) -> std::io::Result<String> {
        let name = format!("measurement-{id}.tsv");
        let mut tsv = format!("{COLUMNS}\n");
        let mut times = [0; INTERVALS];
        for (i, row) in self.0.iter().enumerate() {
            times[i] = row.us;
            let _ = write!(tsv, "{}\t{}", row.frame, row.us);
            for value in row.counters {
                let _ = write!(tsv, "\t{value}");
            }
            tsv.push('\n');
        }
        std::fs::write(path.join(&name), tsv)?;
        times.sort_unstable();
        let mean = times.iter().sum::<u128>() as f64 / INTERVALS as f64;
        let median = (times[59] + times[60]) as f64 / 2.0;
        let p95 = times[113] as f64;
        let slow = times.iter().filter(|&&us| us > 100_000).count();
        let slow_percent = 100.0 * slow as f64 / INTERVALS as f64;
        Ok(format!("file={name} presents=120 fps={:.3} mean-ms={:.3} median-ms={:.3} p95-ms={:.3} over-100ms={slow} over-100ms-pct={slow_percent:.2}",
            1e6 / mean.max(1.0), mean / 1000.0, median / 1000.0, p95 / 1000.0))
    }
}

pub(crate) fn active() -> bool {
    ACTIVE.load(Ordering::Acquire)
}

pub(super) fn begin(id: String, first_frame: u64) {
    let mut window = WINDOW.lock().unwrap_or_else(|e| e.into_inner());
    *window = Some(Window { id, first_frame, previous: None, rows: Vec::with_capacity(INTERVALS) });
    ACTIVE.store(true, Ordering::Release);
}

pub(super) fn cancel(frame: u64) {
    let mut window = WINDOW.lock().unwrap_or_else(|e| e.into_inner());
    complete(&mut window, frame, Err("measurement reset"));
}

pub(crate) fn present(frame: u64, at: Instant, accepted: bool, captured: bool, counters: Counters) {
    let mut guard = WINDOW.lock().unwrap_or_else(|e| e.into_inner());
    let Some(window) = guard.as_mut() else { return };
    if frame < window.first_frame {
        return;
    }
    let outcome = if !accepted {
        Err("DXGI did not accept a present")
    } else if captured {
        Err("capture overlaps measurement")
    } else {
        window.push(Sample { frame, at, counters })
    };
    match outcome {
        Ok(false) => {}
        Ok(true) => complete(&mut guard, frame, Ok(())),
        Err(reason) => complete(&mut guard, frame, Err(reason)),
    }
}

fn complete(window: &mut Option<Window>, frame: u64, result: Result<(), &'static str>) {
    let Some(window) = window.take() else { return };
    ACTIVE.store(false, Ordering::Release);
    let (report, ok, message) = match result {
        Ok(()) => (Some(Report(window.rows)), true, String::new()),
        Err(reason) => (None, false, reason.into()),
    };
    if let Some(Some(control)) = super::CONTROL.get() {
        let _ = control.replies.send(super::Reply { id: window.id, frame, ok, message, report });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn measurement_covers_120_intervals_and_preserves_counter_deltas() {
        let start = Instant::now();
        let mut window = Window { id: "test".into(), first_frame: 700, previous: None, rows: vec![] };
        for i in 0..=120 {
            let full = window.push(Sample {
                frame: 700 + i,
                at: start + Duration::from_millis(i * 125),
                counters: [i * 3; 9],
            }).unwrap();
            assert_eq!(full, i == 120);
        }
        assert_eq!(window.rows[0].counters, [3; 9]);
        let dir = tempfile::tempdir().unwrap();
        let report = Report(window.rows).save(dir.path(), "test").unwrap();
        assert!(report.contains("fps=8.000 mean-ms=125.000 median-ms=125.000 p95-ms=125.000 over-100ms=120"));
        let data = std::fs::read_to_string(dir.path().join("measurement-test.tsv")).unwrap();
        assert_eq!(data.lines().count(), 121);
        assert!(data.lines().last().unwrap().starts_with("820\t125000\t3\t"));
    }
}
