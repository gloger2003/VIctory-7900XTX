//! Optional Win32 diagnostics around the game client, outside the swap chain.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{COLORREF, FILETIME, HWND, LPARAM, LRESULT, POINT, RECT, S_OK, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes, GetSystemTimes};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HRESULT, PCWSTR, w};

const MARGIN: i32 = 8;
const BOTTOM_HEIGHT: i32 = 50;
const SIDE_WIDTH: i32 = 224;
const SIDE_HEIGHT: i32 = 126;
const CLASSIC_WIDTH: i32 = 720;
const CLASSIC_HEIGHT: i32 = 546;
const HISTORY: usize = 120;
const WORK_HISTORY: usize = 60;
const CLASS: PCWSTR = w!("VictoryDiagnostics");

pub(super) struct RendererSample {
    pub prepare_ms: f64,
    pub texture_ms: f64,
    pub gpu_wait_ms: f64,
    pub readback_ms: f64,
    pub gpu_queue_percent: f64,
    pub pipelines: u64,
    pub textures: u64,
}

#[derive(Clone, Copy)]
struct Sample {
    work: [f64; 4],
    load: [Option<f64>; 3],
    queues: [f64; 2],
}

#[derive(Clone, Default)]
pub(super) struct Details {
    pub bottom: [[String; 4]; 2],
    pub left: [String; 3],
    pub right: [String; 5],
}

#[derive(Copy, Clone, PartialEq, Eq)]
#[repr(isize)]
enum Panel {
    Graphs,
    Metrics,
    Timing,
    Resources,
    Classic,
}

impl Panel {
    const SPLIT: [Self; 4] = [Self::Graphs, Self::Metrics, Self::Timing, Self::Resources];
    const ALL: [Self; 5] = [Self::Graphs, Self::Metrics, Self::Timing, Self::Resources, Self::Classic];
}

#[derive(Clone, Default)]
struct Snapshot {
    intervals: VecDeque<f64>,
    samples: VecDeque<Sample>,
    last_present: Option<Instant>,
    identity: [String; 2],
    details: Details,
}

thread_local! {
    static DATA: RefCell<Option<Arc<Mutex<Snapshot>>>> = const { RefCell::new(None) };
    static VIEW: RefCell<Option<Arc<ViewState>>> = const { RefCell::new(None) };
    static WINDOWS: RefCell<Vec<(Panel, HWND)>> = const { RefCell::new(Vec::new()) };
}

pub(super) struct Overlay {
    data: Arc<Mutex<Snapshot>>,
    view: Arc<ViewState>,
    previous_cpu: Option<CpuTimes>,
    logical_cpus: usize,
}

struct ViewState {
    alive: AtomicBool,
    visible: AtomicBool,
}

impl Drop for Overlay {
    fn drop(&mut self) {
        self.view.alive.store(false, Ordering::Release);
    }
}

struct CpuTimes {
    at: Instant,
    process: u64,
    system: u64,
    idle: u64,
}

impl CpuTimes {
    fn sample() -> Option<Self> {
        fn ticks(time: FILETIME) -> u64 {
            (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
        }
        let [
            mut created,
            mut exited,
            mut kernel,
            mut user,
            mut system_kernel,
            mut system_user,
            mut idle,
        ] = [FILETIME::default(); 7];
        // SAFETY: the current-process handle and writable FILETIME outputs.
        unsafe {
            GetProcessTimes(
                GetCurrentProcess(),
                &mut created,
                &mut exited,
                &mut kernel,
                &mut user,
            )
            .ok()?;
            GetSystemTimes(
                Some(&mut idle),
                Some(&mut system_kernel),
                Some(&mut system_user),
            )
            .ok()?;
        }
        Some(Self {
            at: Instant::now(),
            process: ticks(kernel) + ticks(user),
            system: ticks(system_kernel) + ticks(system_user),
            idle: ticks(idle),
        })
    }
}

fn core_load(previous: u64, current: u64, elapsed: Duration, logical_cpus: usize) -> f64 {
    if elapsed.is_zero() {
        return 0.0;
    }
    (current.saturating_sub(previous) as f64 / 10_000_000.0 / elapsed.as_secs_f64())
        .min(logical_cpus as f64)
}

impl Overlay {
    pub(super) fn start(parent: HWND) -> Option<Self> {
        let setting = std::env::var_os("VICTORY_OVERLAY")?;
        let panels: &[Panel] = if setting == "1" || setting == "classic" {
            &[Panel::Classic]
        } else if setting == "split" {
            &Panel::SPLIT
        } else {
            return None;
        };
        let data = Arc::new(Mutex::new(Snapshot::default()));
        let thread_data = data.clone();
        let view = Arc::new(ViewState { alive: AtomicBool::new(true), visible: AtomicBool::new(true) });
        let thread_view = view.clone();
        let parent = parent.0 as usize;
        std::thread::Builder::new()
            .name("victory-overlay".into())
            .spawn(move || {
                DATA.with(|data| data.replace(Some(thread_data)));
                VIEW.with(|view| view.replace(Some(thread_view)));
                match make_windows(HWND(parent as *mut _), panels) {
                    Ok(()) => super::pump(),
                    Err(error) => tracing::warn!(%error, "could not open the diagnostics overlay"),
                }
            })
            .ok()?;
        Some(Self {
            data,
            view,
            previous_cpu: CpuTimes::sample(),
            logical_cpus: std::thread::available_parallelism().map_or(1, usize::from),
        })
    }

    pub(super) fn is_visible(&self) -> bool {
        self.view.visible.load(Ordering::Relaxed)
    }

    pub(super) fn frame(&mut self, frame: u64, token: u64, status: HRESULT, dxgi_ms: f64) {
        if super::panel::pressed() {
            let was_visible = self.view.visible.fetch_xor(true, Ordering::Relaxed);
            if was_visible {
                let mut data = self.data.lock().unwrap_or_else(|error| error.into_inner());
                data.last_present = None;
                return;
            }
            self.previous_cpu = CpuTimes::sample();
        }
        if !self.is_visible() {
            return;
        }
        let now = Instant::now();
        let mut data = self.data.lock().unwrap_or_else(|error| error.into_inner());
        if status == S_OK && let Some(previous) = data.last_present.replace(now) {
            if data.intervals.len() == HISTORY {
                data.intervals.pop_front();
            }
            data.intervals
                .push_back((now - previous).as_secs_f64() * 1000.0);
        }
        data.identity = [
            format!("Frame {frame}   Token {token}"),
            format!("DXGI {dxgi_ms:.2} ms   {:#010x}", status.0 as u32),
        ];
    }

    pub(super) fn details(&mut self, renderer: RendererSample, details: Details) {
        let now = CpuTimes::sample();
        let (process, system) = self.previous_cpu.as_ref().zip(now.as_ref()).map_or(
            (None, None),
            |(previous, current)| {
                let cores = core_load(
                    previous.process,
                    current.process,
                    current.at - previous.at,
                    self.logical_cpus,
                );
                let total = current.system.saturating_sub(previous.system);
                let idle = current.idle.saturating_sub(previous.idle);
                let system =
                    (total > 0).then(|| 100.0 * total.saturating_sub(idle) as f64 / total as f64);
                (Some(100.0 * cores / self.logical_cpus as f64), system)
            },
        );
        self.previous_cpu = now;
        let mut data = self.data.lock().unwrap_or_else(|error| error.into_inner());
        if data.samples.len() == WORK_HISTORY {
            data.samples.pop_front();
        }
        data.samples.push_back(Sample {
            work: [
                renderer.prepare_ms,
                renderer.texture_ms,
                renderer.gpu_wait_ms,
                renderer.readback_ms,
            ],
            load: [process, system, Some(renderer.gpu_queue_percent)],
            queues: [renderer.pipelines as f64, renderer.textures as f64],
        });
        data.details = details;
    }
}

fn graph_columns(width: i32) -> i32 {
    if width >= 960 { 4 } else { 2 }
}

fn panel_layout(width: i32, height: i32) -> [Option<RECT>; 4] {
    let inner = width - 2 * MARGIN;
    let graph_height = if graph_columns(inner) == 4 { 106 } else { 198 };
    if inner < 160 || height < graph_height + BOTTOM_HEIGHT + 3 * MARGIN {
        return [None; 4];
    }
    let top_bottom = MARGIN + graph_height;
    let bottom_top = height - MARGIN - BOTTOM_HEIGHT;
    let side_top = top_bottom + MARGIN;
    let side_bottom = side_top + SIDE_HEIGHT;
    let show_sides = inner >= 960 && side_bottom + MARGIN <= bottom_top;
    [
        Some(RECT {
            left: MARGIN,
            top: MARGIN,
            right: width - MARGIN,
            bottom: top_bottom,
        }),
        Some(RECT {
            left: MARGIN,
            top: bottom_top,
            right: width - MARGIN,
            bottom: height - MARGIN,
        }),
        show_sides.then_some(RECT {
            left: MARGIN,
            top: side_top,
            right: MARGIN + SIDE_WIDTH,
            bottom: side_bottom,
        }),
        show_sides.then_some(RECT {
            left: width - MARGIN - SIDE_WIDTH,
            top: side_top,
            right: width - MARGIN,
            bottom: side_bottom,
        }),
    ]
}

fn make_windows(parent: HWND, panels: &[Panel]) -> windows::core::Result<()> {
    // SAFETY: a private window class and a live presenter window as the owner.
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassExW(&class);
        // A flip-model swap chain can cover a GDI child. An owned popup is
        // composited separately while following the game's window.
        let mut created = Vec::with_capacity(panels.len());
        for &panel in panels {
            match CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                CLASS,
                w!("VIctory renderer diagnostics"),
                WS_POPUP | WS_DISABLED,
                0,
                0,
                0,
                0,
                Some(parent),
                None,
                Some(instance.into()),
                None,
            ) {
                Ok(hwnd) => {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, panel as isize);
                    created.push((panel, hwnd));
                }
                Err(error) => {
                    for (_, hwnd) in created.into_iter().rev() {
                        let _ = DestroyWindow(hwnd);
                    }
                    return Err(error);
                }
            }
        }
        let timer = created[0].1;
        WINDOWS.with(|windows| windows.replace(created));
        refresh_windows(parent);
        SetTimer(Some(timer), 1, 250, None);
        Ok(())
    }
}

fn refresh_windows(owner: HWND) {
    // SAFETY: the windows belong to this overlay thread, and the caller found a live owner.
    unsafe {
        let mut origin = POINT::default();
        let mut client = RECT::default();
        let visible = VIEW.with(|view| view.borrow().as_ref().is_some_and(|v| v.visible.load(Ordering::Relaxed)));
        let has_client = visible
            && !IsIconic(owner).as_bool()
            && IsWindowVisible(owner).as_bool()
            && GetClientRect(owner, &mut client).is_ok()
            && ClientToScreen(owner, &mut origin).as_bool();
        let split = panel_layout(client.right, client.bottom);
        let classic = (client.right >= 320 && client.bottom >= 240).then_some(RECT {
            left: MARGIN,
            top: MARGIN,
            right: (client.right - MARGIN).min(MARGIN + CLASSIC_WIDTH),
            bottom: (client.bottom - MARGIN).min(MARGIN + CLASSIC_HEIGHT),
        });
        WINDOWS.with(|windows| {
            for &(panel, hwnd) in windows.borrow().iter() {
                let area = if !has_client {
                    None
                } else if panel == Panel::Classic {
                    classic
                } else {
                    split[panel as usize]
                };
                let visible = IsWindowVisible(hwnd).as_bool();
                if let Some(area) = area {
                    let mut current = RECT::default();
                    let wanted = RECT {
                        left: origin.x + area.left,
                        top: origin.y + area.top,
                        right: origin.x + area.right,
                        bottom: origin.y + area.bottom,
                    };
                    if !visible || GetWindowRect(hwnd, &mut current).is_err() || current != wanted {
                        let _ = SetWindowPos(
                            hwnd,
                            None,
                            wanted.left,
                            wanted.top,
                            wanted.right - wanted.left,
                            wanted.bottom - wanted.top,
                            SWP_NOACTIVATE | SWP_NOZORDER | SWP_SHOWWINDOW,
                        );
                    }
                    let _ = InvalidateRect(Some(hwnd), None, false);
                } else if visible {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
            }
        });
    }
}

extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: Windows supplies the window handle and message parameters.
    unsafe {
        let panel = Panel::ALL
            .get(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as usize)
            .copied()
            .unwrap_or(Panel::Graphs);
        let size = || {
            let mut rect = RECT::default();
            let _ = GetClientRect(hwnd, &mut rect);
            (rect.right, rect.bottom)
        };
        match message {
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut paint);
                let (width, height) = size();
                paint_buffered(dc, panel, width, height);
                let _ = EndPaint(hwnd, &paint);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_PRINT | WM_PRINTCLIENT => {
                let (width, height) = size();
                paint_panel(HDC(wparam.0 as *mut _), panel, width, height);
                LRESULT(0)
            }
            WM_TIMER => {
                let alive = VIEW.with(|view| view.borrow().as_ref().is_some_and(|v| v.alive.load(Ordering::Acquire)));
                if !alive {
                    let windows = WINDOWS.with(|windows| windows.take());
                    for (_, window) in windows.into_iter().rev() {
                        let _ = DestroyWindow(window);
                    }
                } else if let Ok(owner) = GetWindow(hwnd, GW_OWNER) {
                    refresh_windows(owner);
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                if matches!(panel, Panel::Graphs | Panel::Classic) {
                    let _ = KillTimer(Some(hwnd), 1);
                    PostQuitMessage(0);
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }
}

fn color(red: u32, green: u32, blue: u32) -> COLORREF {
    COLORREF(red | (green << 8) | (blue << 16))
}

fn fill(dc: HDC, left: i32, top: i32, right: i32, bottom: i32, brush: HBRUSH) {
    // SAFETY: the DC and brush are live for this paint operation.
    unsafe {
        FillRect(
            dc,
            &RECT {
                left,
                top,
                right,
                bottom,
            },
            brush,
        )
    };
}

fn text(dc: HDC, x: i32, y: i32, value: &str, tint: COLORREF) {
    if value.is_empty() {
        return;
    }
    let utf16: Vec<u16> = value.encode_utf16().collect();
    // SAFETY: a live DC and initialized UTF-16 buffer.
    unsafe {
        SetTextColor(dc, tint);
        let _ = TextOutW(dc, x, y, &utf16);
    }
}

fn paint_buffered(dc: HDC, panel: Panel, width: i32, height: i32) {
    if dc.is_invalid() || width <= 0 || height <= 0 {
        return;
    }
    // SAFETY: the bitmap is selected only into our memory DC and restored before deletion.
    unsafe {
        let buffer_dc = CreateCompatibleDC(Some(dc));
        if buffer_dc.is_invalid() {
            return;
        }
        let bitmap = CreateCompatibleBitmap(dc, width, height);
        if !bitmap.is_invalid() {
            let previous = SelectObject(buffer_dc, bitmap.into());
            paint_panel(buffer_dc, panel, width, height);
            let _ = BitBlt(dc, 0, 0, width, height, Some(buffer_dc), 0, 0, SRCCOPY);
            SelectObject(buffer_dc, previous);
            let _ = DeleteObject(bitmap.into());
        } else {
            paint_panel(dc, panel, width, height);
        }
        let _ = DeleteDC(buffer_dc);
    }
}

fn graph_height(value: f64, limit: f64, height: i32) -> i32 {
    (value.clamp(0.0, limit) / limit * f64::from(height)).round() as i32
}

fn chart_line(
    dc: HDC,
    area: RECT,
    samples: &VecDeque<Sample>,
    limit: f64,
    tint: COLORREF,
    value: impl Fn(&Sample) -> Option<f64>,
) {
    // SAFETY: a live DC; the pen is restored before the new pen is deleted.
    unsafe {
        let pen = CreatePen(PS_SOLID, 1, tint);
        if pen.is_invalid() {
            return;
        }
        let original = SelectObject(dc, pen.into());
        let width = (area.right - area.left - 1) as usize;
        let height = area.bottom - area.top - 1;
        let skip = WORK_HISTORY - samples.len();
        let mut connected = false;
        for (i, sample) in samples.iter().enumerate() {
            let Some(number) = value(sample) else {
                connected = false;
                continue;
            };
            let x = area.left + ((skip + i) * width / (WORK_HISTORY - 1)) as i32;
            let y = area.bottom - 1 - graph_height(number, limit, height);
            if connected {
                let _ = LineTo(dc, x, y);
            } else {
                let _ = MoveToEx(dc, x, y, None);
                let _ = SetPixelV(dc, x, y, tint);
            }
            connected = true;
        }
        SelectObject(dc, original);
        let _ = DeleteObject(pen.into());
    }
}

fn label(dc: HDC, area: RECT, value: &str, tint: COLORREF) {
    if value.is_empty() || area.right <= area.left || area.bottom <= area.top {
        return;
    }
    let mut utf16: Vec<u16> = value.encode_utf16().collect();
    let mut area = area;
    // SAFETY: a live DC and a writable UTF-16 slice.
    unsafe {
        SetTextColor(dc, tint);
        DrawTextW(
            dc,
            &mut utf16,
            &mut area,
            DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
    }
}

fn row(
    dc: HDC,
    area: RECT,
    values: impl IntoIterator<Item = (impl AsRef<str>, COLORREF)>,
    count: i32,
) {
    let width = area.right - area.left;
    for (i, (value, tint)) in values.into_iter().enumerate() {
        let i = i as i32;
        let cell = RECT {
            left: area.left + width * i / count,
            right: area.left + width * (i + 1) / count - 4,
            ..area
        };
        label(dc, cell, value.as_ref(), tint);
    }
}

fn paint_intervals(dc: HDC, plot: RECT, data: &Snapshot) -> (String, String) {
    let mut sorted: Vec<_> = data.intervals.iter().copied().collect();
    sorted.sort_unstable_by(f64::total_cmp);
    let samples = sorted.len();
    let mean = sorted.iter().sum::<f64>() / samples.max(1) as f64;
    let p95 = sorted
        .get(samples.saturating_sub(samples / 20 + 1))
        .copied()
        .unwrap_or(0.0);
    let peak = sorted.last().copied().unwrap_or(0.0);
    let current = data.intervals.back().copied().unwrap_or(0.0);
    let scale = p95.max(66.7);
    let width = (plot.right - plot.left) as usize;
    let height = plot.bottom - plot.top;
    // SAFETY: the DC is live and all three brushes are freed before returning.
    unsafe {
        let guide = CreateSolidBrush(color(72, 89, 113));
        let bar = CreateSolidBrush(color(93, 216, 182));
        let slow = CreateSolidBrush(color(255, 179, 97));
        for target in [16.7, 33.3] {
            let y = plot.bottom - graph_height(target, scale, height);
            fill(dc, plot.left, y, plot.right, y + 1, guide);
        }
        for (i, ms) in data.intervals.iter().enumerate() {
            let i = HISTORY - samples + i;
            let x = plot.left + (i * width / HISTORY) as i32;
            let next = plot.left + ((i + 1) * width / HISTORY) as i32;
            let height = graph_height(*ms, scale, height).max(1);
            fill(
                dc,
                x,
                plot.bottom - height,
                (next - 1).max(x + 1),
                plot.bottom,
                if *ms > 50.0 { slow } else { bar },
            );
        }
        for brush in [guide, bar, slow] {
            let _ = DeleteObject(brush.into());
        }
    }
    (
        format!("Frame time  {current:.1} ms  ·  P95 {p95:.1}"),
        format!("Avg {mean:.1}  Max {peak:.1}  ·  {samples}/120 presents"),
    )
}

fn paint_graphs(dc: HDC, width: i32, height: i32, data: &Snapshot, ink: COLORREF, muted: COLORREF) {
    let cyan = color(93, 216, 182);
    let amber = color(255, 179, 97);
    let blue = color(122, 175, 255);
    let pink = color(236, 147, 210);
    let columns = graph_columns(width);
    let rows = 4 / columns;
    let (w, h) = ((width - 16) / columns, (height - 12) / rows);
    let work_limit = data
        .samples
        .iter()
        .flat_map(|s| s.work)
        .fold(16.7, f64::max);
    let peaks = [0, 1].map(|i| data.samples.iter().map(|s| s.queues[i]).fold(1.0, f64::max));
    // SAFETY: the brush lives for this paint and is never selected into the DC.
    let graph = unsafe { CreateSolidBrush(color(27, 38, 54)) };
    for i in 0..4 {
        let left = 8 + (i % columns) * w;
        let top = 6 + (i / columns) * h;
        let right = left + w - 8;
        let plot = RECT {
            left,
            top: top + 22,
            right,
            bottom: top + h - 21,
        };
        let header = RECT {
            left,
            top,
            right,
            bottom: plot.top,
        };
        let footer = RECT {
            left,
            top: plot.bottom + 2,
            right,
            bottom: top + h,
        };
        fill(dc, plot.left, plot.top, plot.right, plot.bottom, graph);
        match i {
            0 => {
                let (title, stats) = paint_intervals(dc, plot, data);
                label(dc, header, &title, ink);
                label(dc, footer, &stats, muted);
            }
            1 => {
                label(
                    dc,
                    header,
                    &format!("Work / frame  (0–{work_limit:.0} ms)"),
                    ink,
                );
                let names = [
                    ("Prep", cyan),
                    ("Textures", amber),
                    ("Wait", blue),
                    ("Readback", pink),
                ];
                for (j, &(_, tint)) in names.iter().enumerate() {
                    chart_line(dc, plot, &data.samples, work_limit, tint, |s| {
                        Some(s.work[j])
                    });
                }
                row(dc, footer, names, 4);
            }
            2 => {
                label(dc, header, "Load  (0–100%)", ink);
                let names = [("Game CPU", cyan), ("System", amber), ("GPU queue", blue)];
                for (j, &(_, tint)) in names.iter().enumerate() {
                    chart_line(dc, plot, &data.samples, 100.0, tint, |s| s.load[j]);
                }
                row(
                    dc,
                    footer,
                    names.into_iter().enumerate().map(|(j, (name, tint))| {
                        let last = data.samples.back().and_then(|s| s.load[j]);
                        (
                            last.map_or_else(|| name.to_owned(), |v| format!("{name} {v:.0}%")),
                            tint,
                        )
                    }),
                    3,
                );
            }
            _ => {
                label(dc, header, "Queues  (independent scales)", ink);
                let names = [("PSO", blue), ("Textures", amber)];
                for (j, &(_, tint)) in names.iter().enumerate() {
                    chart_line(dc, plot, &data.samples, peaks[j], tint, |s| {
                        Some(s.queues[j])
                    });
                }
                row(
                    dc,
                    footer,
                    names.into_iter().enumerate().map(|(j, (name, tint))| {
                        let last = data.samples.back().map_or(0.0, |s| s.queues[j]);
                        (format!("{name} {last:.0}/{:.0}", peaks[j]), tint)
                    }),
                    2,
                );
            }
        }
    }
    // SAFETY: fills above have finished using the brush.
    unsafe {
        let _ = DeleteObject(graph.into());
    }
}

fn paint_panel(dc: HDC, panel: Panel, width: i32, height: i32) {
    if dc.is_invalid() || width <= 0 || height <= 0 {
        return;
    }
    let data = DATA.with(|data| {
        data.borrow()
            .as_ref()
            .map(|data| data.lock().unwrap_or_else(|e| e.into_inner()).clone())
            .unwrap_or_default()
    });
    let ink = color(232, 239, 248);
    let muted = color(163, 181, 204);
    // SAFETY: the paint DC is live and its original font is restored after painting.
    let previous = unsafe {
        let background = if panel == Panel::Classic { color(0, 0, 0) } else { color(16, 23, 35) };
        let brush = CreateSolidBrush(background);
        fill(dc, 0, 0, width, height, brush);
        let _ = DeleteObject(brush.into());
        SetBkMode(dc, TRANSPARENT);
        SelectObject(dc, GetStockObject(DEFAULT_GUI_FONT))
    };
    match panel {
        Panel::Classic => {
            paint_graphs(dc, width, 278, &data, ink, muted);
            for (i, values) in data.details.bottom.iter().flat_map(|values| values.chunks_exact(2)).enumerate() {
                let top = 284 + i as i32 * 20;
                row(dc, RECT { left: 8, top, right: width - 4, bottom: top + 20 },
                    values.iter().map(|value| (value, ink)), 2);
            }
            let timing = data.identity.iter().chain(&data.details.left);
            for (i, (left, right)) in timing.zip(&data.details.right).enumerate() {
                let top = 372 + i as i32 * 20;
                row(dc, RECT { left: 8, top, right: width - 4, bottom: top + 20 },
                    [(left, muted), (right, ink)], 2);
            }
        }
        Panel::Graphs => paint_graphs(dc, width, height, &data, ink, muted),
        Panel::Metrics => {
            for (i, values) in data.details.bottom.iter().enumerate() {
                let top = 4 + i as i32 * 21;
                let area = RECT {
                    left: 8,
                    top,
                    right: width - 4,
                    bottom: top + 21,
                };
                row(
                    dc,
                    area,
                    values.iter().map(|value| (value, ink)),
                    values.len() as i32,
                );
            }
        }
        Panel::Timing => {
            let age = data.last_present.map_or_else(
                || "Waiting for first present".to_owned(),
                |last| {
                    format!(
                        "Last present {:.0} ms ago",
                        last.elapsed().as_secs_f64() * 1000.0
                    )
                },
            );
            for (i, value) in [&age]
                .into_iter()
                .chain(&data.identity)
                .chain(&data.details.left)
                .enumerate()
            {
                text(
                    dc,
                    8,
                    6 + i as i32 * 18,
                    value,
                    if i == 0 { ink } else { muted },
                );
            }
        }
        Panel::Resources => {
            for (i, value) in data.details.right.iter().enumerate() {
                text(dc, 8, 6 + i as i32 * 18, value, ink);
            }
        }
    }
    // SAFETY: same live paint DC and its original font.
    unsafe {
        SelectObject(dc, previous);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_multicore_cpu_sample_can_exceed_one_core_but_not_the_machine_capacity() {
        let elapsed = std::time::Duration::from_secs(2);
        assert_eq!(core_load(10_000_000, 60_000_000, elapsed, 8), 2.5);
        assert_eq!(core_load(10_000_000, 200_000_000, elapsed, 8), 8.0);
        assert_eq!(core_load(10_000_000, 9_000_000, elapsed, 8), 0.0);
    }

    #[test]
    fn plotted_samples_are_clamped_to_the_chart() {
        assert_eq!(graph_height(25.0, 100.0, 60), 15);
        assert_eq!(graph_height(500.0, 100.0, 60), 60);
        assert_eq!(graph_height(-5.0, 100.0, 60), 0);
    }

    #[test]
    fn panels_stay_on_the_edges_and_hide_the_sides_on_narrow_clients() {
        let [top, bottom, left, right] = panel_layout(1920, 1080).map(Option::unwrap);
        assert_eq!((top.left, top.right), (MARGIN, 1920 - MARGIN));
        assert_eq!(
            (bottom.left, bottom.right, bottom.bottom),
            (top.left, top.right, 1080 - MARGIN)
        );
        assert_eq!((left.left, right.right), (top.left, top.right));
        assert!(top.bottom < left.top && left.right < right.left && left.bottom < bottom.top);
        let narrow = panel_layout(800, 600);
        assert!(narrow[..2].iter().all(Option::is_some));
        assert!(narrow[2..].iter().all(Option::is_none));
        assert!(panel_layout(100, 50).iter().all(Option::is_none));
    }

    #[test]
    fn buffered_paint_copies_all_four_charts_to_the_destination() {
        let (width, height) = (1280, 106);
        let mut info = BITMAPINFO::default();
        info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = width;
        info.bmiHeader.biHeight = height;
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        let mut bits = std::ptr::null_mut();
        // SAFETY: both DCs use bitmaps they own; only initialized GDI handles are passed in.
        let colors = unsafe {
            let dc = CreateCompatibleDC(None);
            assert!(!dc.is_invalid());
            let bitmap = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
            let old = SelectObject(dc, bitmap.into());
            paint_buffered(dc, Panel::Graphs, width, height);
            let colors = [20, 336, 652, 968].map(|x| GetPixel(dc, x, 40));
            SelectObject(dc, old);
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(dc);
            colors
        };
        assert_eq!(colors, [color(27, 38, 54); 4]);
    }

    #[test]
    fn all_panels_paint_before_the_first_metrics_sample() {
        // SAFETY: an owned 32-bit bitmap and a live memory DC.
        unsafe {
            let dc = CreateCompatibleDC(None);
            assert!(!dc.is_invalid());
            let bitmap = CreateBitmap(1280, CLASSIC_HEIGHT, 1, 32, None);
            assert!(!bitmap.is_invalid());
            let old = SelectObject(dc, bitmap.into());
            for panel in Panel::SPLIT {
                paint_buffered(dc, panel, 1280, 106);
                assert_eq!(GetPixel(dc, 0, 0), color(16, 23, 35));
            }
            paint_buffered(dc, Panel::Classic, CLASSIC_WIDTH, CLASSIC_HEIGHT);
            assert_eq!(GetPixel(dc, 0, 0), color(0, 0, 0));
            SelectObject(dc, old);
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(dc);
        }
    }
}
