//! Runs against the live desktop: shows a small test window and captures it back.

use crate::capture::{self, Frame, Monitor};
use crate::gpu::Gpu;
use crate::image::Image;
use crate::overlay::RecordRequest;
use crate::ui::{Surface, rect, rgb};
use crate::win::{self, Create, Handler};
use crate::{player, recorder};
use std::rc::Rc;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::WindowsAndMessaging::*;

struct Inert;
impl Handler for Inert {
    fn message(&self, _: HWND, _: u32, _: WPARAM, _: LPARAM) -> Option<LRESULT> {
        None
    }
}

const W: i32 = 768;
const H: i32 = 192;

/// A window with a pattern, removed when dropped.
struct Pattern(HWND, Surface);

impl Drop for Pattern {
    fn drop(&mut self) {
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

fn settle(ms: u64) {
    for _ in 0..ms / 10 {
        win::pump();
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Shows a pattern on `m` through a surface of the given kind.
fn open(gpu: &Rc<Gpu>, m: &Monitor, float: bool, draw: impl Fn(&crate::ui::Canvas)) -> Pattern {
    let (x, y) = (m.rect.left + 40, m.rect.top + 40);
    let hwnd = win::create(
        Rc::new(Inert),
        Create {
            class: win::CLASS,
            title: "Mellowcap test",
            ex: WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
            style: WS_POPUP,
            rect: RECT { left: x, top: y, right: x + W, bottom: y + H },
            parent: None,
        },
    )
    .unwrap();
    let surface = Surface::new(gpu, hwnd, W as u32, H as u32, float.then_some(m.white)).unwrap();
    surface.paint(1.0, |c| draw(c)).unwrap();
    let _ = unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
    settle(200);
    Pattern(hwnd, surface)
}

/// Shows a pattern and captures the monitor.
fn show(gpu: &Rc<Gpu>, m: &Monitor, float: bool, draw: impl Fn(&crate::ui::Canvas)) -> (Frame, i32, i32) {
    let _pattern = open(gpu, m, float, draw);
    (capture::grab(gpu, m).unwrap(), 40, 40)
}

/// The tests share the screen, so only one runs at a time.
static SCREEN: Mutex<()> = Mutex::new(());

fn setup() -> (MutexGuard<'static, ()>, Rc<Gpu>, Vec<Monitor>) {
    let turn = SCREEN.lock().unwrap_or_else(|e| e.into_inner());
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    (turn, Rc::new(Gpu::new().unwrap()), capture::monitors().unwrap())
}

fn pattern(i: u32) -> u32 {
    if i < 256 { i * 0x010101 } else { (i - 256) << 16 | (511 - i) << 8 | (i * 7) % 256 }
}

/// Every SDR colour must come back exactly as the application drew it, on every monitor.
#[test]
fn sdr_content_is_bit_exact() {
    let (_turn, gpu, monitors) = setup();
    for m in &monitors {
        let (frame, x, y) = show(&gpu, m, false, |c| {
            for i in 0..512 {
                c.fill(rect((i % 256) as f32 * 3.0, (i / 256) as f32 * 96.0, 3.0, 96.0), rgb(pattern(i)));
            }
        });
        let img = frame.read_sdr(&gpu, x, y, W as u32, H as u32).unwrap();
        for i in 0..512 {
            let p = img.pixel((i % 256) * 3 + 1, (i / 256) * 96 + 48);
            let got = (p[2] as u32) << 16 | (p[1] as u32) << 8 | p[0] as u32;
            assert_eq!(got, pattern(i), "colour {i} on {:?} (hdr {})", m.rect, m.hdr);
        }
        println!("{:?} hdr {} white {}: 512 colours exact", m.rect, m.hdr, m.white);
    }
}

/// Highlights keep their steps instead of clipping, and distant SDR content stays exact.
#[test]
fn hdr_highlights_keep_detail() {
    let (_turn, gpu, monitors) = setup();
    let Some(m) = monitors.iter().find(|m| m.hdr) else {
        println!("no HDR monitor, skipped");
        return;
    };
    let (frame, x, y) = show(&gpu, m, true, |c| {
        c.fill(rect(0.0, 0.0, W as f32, H as f32), rgb(0xffffff));
        for i in 0..8 {
            let v = m.white * (0.25 + i as f32 * 0.5);
            unsafe {
                c.brush.SetColor(&D2D1_COLOR_F { r: v, g: v * 0.5, b: v * 0.25, a: 1.0 });
                c.dc.FillRectangle(&rect(i as f32 * 48.0, 0.0, 48.0, H as f32).d2d(), c.brush);
            }
        }
    });
    let img = frame.read_sdr(&gpu, x, y, W as u32, H as u32).unwrap();
    let steps: Vec<[u8; 4]> = (0..8).map(|i| img.pixel(i * 48 + 24, 96)).collect();
    println!("steps (bgra) {steps:?}");
    for s in steps.windows(2) {
        assert!(s[1][2] > s[0][2] && s[1][1] > s[0][1], "highlight steps merged: {s:?}");
    }
    assert_eq!(&img.pixel(W as u32 - 100, 96)[..3], &[255; 3], "white far from the highlight changed");
}

/// Records a pattern on every monitor, then trims the video and exports it as GIF. Colours
/// must survive, including the steps of HDR highlights.
#[test]
fn recording_keeps_colours() {
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).unwrap() };
    let (_turn, gpu, monitors) = setup();
    for (n, m) in monitors.iter().enumerate() {
        let draw = |c: &crate::ui::Canvas, tick: i32| {
            c.fill(rect(0.0, 0.0, W as f32, H as f32), rgb(0xffffff));
            c.fill(rect(400.0 + (tick * 4 % 300) as f32, 0.0, 40.0, H as f32), rgb(0x3060c0));
            for i in 0..8 {
                c.fill(rect(i as f32 * 48.0, 0.0, 48.0, 96.0), rgb(BLOCKS[i as usize]));
                let v = 0.25 + i as f32 * 0.5;
                if m.hdr {
                    let v = v * m.white;
                    unsafe {
                        c.brush.SetColor(&D2D1_COLOR_F { r: v, g: v * 0.5, b: v * 0.25, a: 1.0 });
                        c.dc.FillRectangle(&rect(i as f32 * 48.0, 96.0, 48.0, 96.0).d2d(), c.brush);
                    }
                }
            }
        };
        let pattern = open(&gpu, m, m.hdr, |c| draw(c, 0));
        let (left, top) = (m.rect.left + 40, m.rect.top + 40);
        let request = RecordRequest {
            monitor: m.clone(),
            rect: RECT { left, top, right: left + W, bottom: top + H },
            mic: false,
            audio: false,
        };
        let dir = std::env::temp_dir();
        let file = |ext: &str| dir.join(format!("mellowcap-test-{}-{n}.{ext}", std::process::id()));
        let (video, short, gif) = (file("mp4"), file("short.mp4"), file("gif"));
        let (tx, rx) = std::sync::mpsc::channel();
        let shared = recorder::start(request, video.clone(), Box::new(move |r| tx.send(r).unwrap()));
        let began = Instant::now();
        for tick in 0.. {
            if began.elapsed().as_millis() > 1500 {
                break;
            }
            pattern.1.pace();
            pattern.1.paint(1.0, |c| draw(c, tick)).unwrap();
            settle(10);
        }
        shared.stop.store(true, std::sync::atomic::Ordering::Release);
        rx.recv_timeout(Duration::from_secs(10)).unwrap().unwrap().unwrap();

        let length = player::duration(&video).unwrap();
        assert!((0.8..1.8).contains(&length), "recorded {length} s");
        player::trim(&video, &short, 0.2, 0.7).unwrap();
        let trimmed = player::duration(&short).unwrap();
        assert!((0.45..0.55).contains(&trimmed), "trimmed to {trimmed} s");
        player::export_gif(&short, &gif, true).unwrap();
        let img = Image::load(&gif).unwrap();
        for f in [&video, &short, &gif] {
            let _ = std::fs::remove_file(f);
        }

        assert_eq!((img.width, img.height), (W as u32, H as u32));
        for (i, want) in BLOCKS.iter().enumerate() {
            let p = img.pixel(i as u32 * 48 + 24, 48);
            let want = [*want as u8, (*want >> 8) as u8, (*want >> 16) as u8];
            println!("block {i}: {:?} expected {want:?}", &p[..3]);
            assert!(p.iter().zip(want).all(|(a, b)| a.abs_diff(b) <= 12), "block {i} changed colour");
        }
        if m.hdr {
            let steps: Vec<[u8; 4]> = (0..8).map(|i| img.pixel(i * 48 + 24, 144)).collect();
            println!("highlights (bgra) {steps:?}");
            // The last steps are closer together than 256 GIF colours can show.
            for (i, s) in steps.windows(2).enumerate() {
                assert!(s[1][1] > s[0][1] || i > 3 && s[1][1] == s[0][1], "highlight steps merged: {s:?}");
            }
            let last = steps[7];
            assert!(last[1] < 200 && last[0] < 150, "highlight lost its colour: {last:?}");
        }
    }
}

const BLOCKS: [u32; 8] = [0x000000, 0x404040, 0x808080, 0xc0c0c0, 0xc02020, 0x20c020, 0x2020c0, 0xc0c020];
