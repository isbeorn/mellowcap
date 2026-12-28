//! The clipboard. Pictures are only offered there: a program gets the PNG file or the bitmap when
//! it asks for them. Most ask for one of the two or for none, and Windows would hold two copies of
//! everything until something else is copied, which are 80 MB for a 4K screenshot. It also means
//! that a screenshot can be pasted before it is compressed.

use crate::image::{Picture, copy_opaque, rows, to_png};
use crate::win::{self, Create, Handler};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Ole::*;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

/// Memory for the clipboard, which takes it over.
pub struct Global(HGLOBAL);

impl Global {
    fn new(len: usize, write: impl FnOnce(&mut [u8])) -> Result<Self> {
        unsafe {
            let memory = Self(GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, len.max(1))?);
            let p = GlobalLock(memory.0) as *mut u8;
            if p.is_null() {
                return Err(Error::from_thread());
            }
            write(std::slice::from_raw_parts_mut(p, len));
            let _ = GlobalUnlock(memory.0);
            Ok(memory)
        }
    }

    pub fn from(bytes: &[u8]) -> Result<Self> {
        Self::new(bytes.len(), |out| out.copy_from_slice(bytes))
    }

    /// Only while the clipboard is open, or to answer `WM_RENDERFORMAT`.
    fn hand_over(self, format: u32) -> Result<()> {
        unsafe { SetClipboardData(format, Some(HANDLE(self.0.0)))? };
        std::mem::forget(self);
        Ok(())
    }
}

impl Drop for Global {
    fn drop(&mut self) {
        let _ = unsafe { GlobalFree(Some(self.0)) };
    }
}

/// Runs `f` with the clipboard open.
fn open<T>(owner: HWND, f: impl FnOnce() -> Result<T>) -> Result<T> {
    unsafe {
        // Another application may hold the clipboard for a moment. Nobody waits for the thread of
        // the pictures, so it can be more patient.
        let ours = OWNER.get() == Some(&(owner.0 as isize));
        let most = if ours { 400 } else { 40 };
        let mut tries = 0;
        while let Err(e) = OpenClipboard(Some(owner)) {
            tries += 1;
            if tries > most {
                return Err(e);
            }
            if ours {
                // It may be waiting for a picture from this thread.
                let _ = PeekMessageW(&mut MSG::default(), None, 0, 0, PM_NOREMOVE | PM_QS_SENDMESSAGE);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let result = f();
        let _ = CloseClipboard();
        result
    }
}

/// Replaces the content of the clipboard. `owner` gets `WM_RENDERFORMAT` for formats without data.
pub fn set_clipboard(owner: HWND, formats: Vec<(u32, Option<Global>)>) -> Result<()> {
    open(owner, || {
        unsafe { EmptyClipboard()? };
        for (format, memory) in formats {
            match memory {
                Some(memory) => memory.hand_over(format)?,
                None => unsafe {
                    // The answer is always NULL, so only the error tells whether it worked.
                    SetLastError(ERROR_SUCCESS);
                    let _ = SetClipboardData(format, None);
                    GetLastError().ok()?;
                },
            }
        }
        Ok(())
    })
}

/// Bottom-up 32-bit DIB. Transparent areas become white because DIB consumers ignore alpha.
/// `write` gets the memory for the pixels.
fn dib((w, h): (u32, u32), write: impl FnOnce(&mut [u8])) -> Result<Global> {
    const HEAD: usize = size_of::<BITMAPINFOHEADER>();
    let size = w as usize * h as usize * 4;
    let header = BITMAPINFOHEADER {
        biSize: HEAD as u32,
        biWidth: w as i32,
        biHeight: h as i32,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        biSizeImage: size as u32,
        ..Default::default()
    };
    Global::new(HEAD + size, |out| {
        let (head, pixels) = out.split_at_mut(HEAD);
        head.copy_from_slice(unsafe { std::slice::from_raw_parts((&raw const header).cast(), HEAD) });
        write(pixels);
    })
}

/// Puts BGRA8 pixels on white.
fn flatten(out: &mut [u8], row: &[u8]) {
    for (o, p) in out.chunks_exact_mut(4).zip(row.chunks_exact(4)) {
        let a = p[3] as u32;
        let mix = |c: u8| ((c as u32 * a + 255 * (255 - a) + 127) / 255) as u8;
        o.copy_from_slice(&[mix(p[0]), mix(p[1]), mix(p[2]), 255]);
    }
}

fn dib_from_picture(img: &dyn Picture) -> Result<Global> {
    let (size, opaque) = (img.size(), img.is_opaque());
    dib(size, |out| {
        rows(out, size.0 as usize * 4, |y, out| {
            let row = img.row(size.1 as usize - 1 - y);
            if opaque { copy_opaque(out, &row) } else { flatten(out, &row) }
        });
    })
}

/// The same from the file of `to_png`.
fn dib_from_png(png: &[u8]) -> Result<Global> {
    let failed = |e: png::DecodingError| Error::new(E_FAIL, e.to_string());
    let mut reader = png::Decoder::new(std::io::Cursor::new(png)).read_info().map_err(failed)?;
    let size = reader.info().size();
    let opaque = reader.info().color_type == png::ColorType::Rgb;
    let mut result = Ok(());
    let dib = dib(size, |out| {
        for out in out.chunks_exact_mut(size.0 as usize * 4).rev() {
            let row = match reader.next_row() {
                Ok(Some(row)) => row,
                Ok(None) => return,
                Err(e) => return result = Err(failed(e)),
            };
            if opaque {
                let pixels = row.data().as_chunks::<3>().0;
                out.as_chunks_mut().0.iter_mut().zip(pixels).for_each(|(o, p)| *o = [p[2], p[1], p[0], 255]);
            } else {
                let pixels: Vec<u8> = row.data().as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0], p[3]]).collect();
                flatten(out, &pixels);
            }
        }
    })?;
    result.map(|_| dib)
}

/// A picture for the clipboard.
pub struct Offer {
    /// Until `settle`.
    picture: Mutex<Option<Arc<dyn Picture>>>,
    png: OnceLock<Vec<u8>>,
    /// False for copies the user didn't ask for. They stay out of the clipboard history and of
    /// the clipboard that Windows shares between devices.
    keep: bool,
    copied: OnceLock<bool>,
}

impl Offer {
    /// Compresses the picture. Waits if another thread is at it.
    pub fn compress(&self) -> &[u8] {
        let picture = self.picture.lock().unwrap().clone();
        self.png.get_or_init(|| to_png(picture.as_deref().expect("a picture or its file")))
    }

    /// Waits until the clipboard has the picture. Returns false if it couldn't be opened.
    pub fn copied(&self) -> bool {
        *self.copied.wait()
    }

    fn render(&self, format: u32) -> Result<()> {
        let bitmap = format == CF_DIB.0 as u32;
        let picture = self.picture.lock().unwrap().clone().filter(|_| bitmap);
        let data = match picture {
            Some(picture) => dib_from_picture(&*picture),
            None if bitmap => dib_from_png(self.compress()),
            None => Global::from(self.compress()),
        };
        data?.hand_over(format)
    }
}

/// The last one.
static LAST: Mutex<Weak<Offer>> = Mutex::new(Weak::new());

/// From now on bitmaps come from the file, which takes 60 ms longer for a 4K screenshot. Most are
/// pasted right after they were taken, and until `Gpu::trim` runs the driver would keep the memory
/// anyway.
pub fn settle() {
    if let Some(offer) = LAST.lock().unwrap().upgrade()
        && offer.png.get().is_some()
    {
        offer.picture.lock().unwrap().take();
    }
}

/// Waits until the clipboard has the last picture, but only for a moment.
pub fn wait_a_moment() {
    let Some(offer) = LAST.lock().unwrap().upgrade() else { return };
    let started = Instant::now();
    while offer.copied.get().is_none() && started.elapsed() < Duration::from_millis(5) {
        std::thread::sleep(Duration::from_micros(200));
    }
}

/// Offers a picture on the clipboard. Doesn't wait for that. The caller should `compress` it soon,
/// because it stays in memory until then.
pub fn offer(picture: Arc<dyn Picture>, keep: bool) -> Arc<Offer> {
    let offer = Arc::new(Offer {
        picture: Mutex::new(Some(picture)),
        png: OnceLock::new(),
        keep,
        copied: OnceLock::new(),
    });
    *LAST.lock().unwrap() = Arc::downgrade(&offer);
    let p = Arc::into_raw(offer.clone());
    if unsafe { PostMessageW(Some(owner()), WM_OFFER, WPARAM(0), LPARAM(p as isize)).is_err() } {
        drop(unsafe { Arc::from_raw(p) });
        let _ = offer.copied.set(false);
    }
    offer
}

const WM_OFFER: u32 = WM_APP;

fn formats() -> [u32; 2] {
    [CF_DIB.0 as u32, unsafe { RegisterClipboardFormatW(w!("PNG")) }]
}

/// The window that owns the pictures on the clipboard. It has its own thread, so that programs
/// that paste never wait for our other windows, and those never for the clipboard.
struct Owner {
    offer: RefCell<Option<Arc<Offer>>>,
}

static OWNER: OnceLock<isize> = OnceLock::new();

/// Makes the window on the first call.
pub fn owner() -> HWND {
    let window = OWNER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let window = win::create(
                Rc::new(Owner { offer: Default::default() }),
                Create {
                    class: win::CLASS,
                    title: "",
                    ex: WINDOW_EX_STYLE(0),
                    style: WS_POPUP,
                    rect: RECT::default(),
                    parent: Some(HWND_MESSAGE),
                },
            );
            let _ = tx.send(window.as_ref().map_or(0, |w| w.0 as isize));
            let mut msg = MSG::default();
            while window.is_ok() && unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
                unsafe { DispatchMessageW(&msg) };
            }
        });
        rx.recv().unwrap_or(0)
    });
    HWND(*window as _)
}

/// Makes the picture independent of this process. Must run before it ends.
pub fn close() {
    if let Some(window) = OWNER.get() {
        unsafe { SendMessageW(HWND(*window as _), WM_CLOSE, None, None) };
    }
}

/// The same after a crash, when the thread of the window may hang.
pub fn close_after_crash() {
    if let Some(window) = OWNER.get() {
        let window = HWND(*window as _);
        unsafe {
            if GetWindowThreadProcessId(window, None) != GetCurrentThreadId() {
                SendMessageTimeoutW(window, WM_CLOSE, WPARAM(0), LPARAM(0), SMTO_NORMAL, 2000, None);
            }
        }
    }
}

impl Owner {
    fn put(&self, window: HWND, offer: Arc<Offer>) -> Result<()> {
        let mut all: Vec<_> = formats().map(|f| (f, None)).into();
        if !offer.keep {
            for name in [w!("CanIncludeInClipboardHistory"), w!("CanUploadToCloudClipboard")] {
                all.push((unsafe { RegisterClipboardFormatW(name) }, Some(Global::from(&[0; 4])?)));
            }
        }
        set_clipboard(window, all)?;
        *self.offer.borrow_mut() = Some(offer);
        Ok(())
    }

    fn render(&self, format: u32) {
        let offer = self.offer.borrow().clone();
        if let Some(Err(e)) = offer.map(|o| o.render(format)) {
            crate::log!("clipboard format {format} failed: {e}");
        }
    }
}

impl Handler for Owner {
    fn message(&self, hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        match msg {
            WM_OFFER => {
                let offer = unsafe { Arc::from_raw(lp.0 as *const Offer) };
                let result = self.put(hwnd, offer.clone());
                if let Err(e) = &result {
                    crate::log!("copy failed: {e}");
                }
                let _ = offer.copied.set(result.is_ok());
            }
            WM_RENDERFORMAT => self.render(wp.0 as u32),
            // The window closes and still has the picture.
            WM_RENDERALLFORMATS => {
                let _ = open(hwnd, || {
                    if unsafe { GetClipboardOwner() }.is_ok_and(|o| o == hwnd) {
                        formats().into_iter().for_each(|f| self.render(f));
                    }
                    Ok(())
                });
            }
            // Somebody has copied something else.
            WM_DESTROYCLIPBOARD => drop(self.offer.take()),
            WM_NCDESTROY => {
                unsafe { PostQuitMessage(0) };
                return None;
            }
            _ => return None,
        }
        Some(LRESULT(0))
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::image::Image;

    link!("user32.dll" "system" fn CreateWindowStationW(name: PCWSTR, flags: u32, access: u32, security: usize) -> isize);
    link!("user32.dll" "system" fn CreateDesktopW(name: PCWSTR, device: usize, mode: usize, flags: u32, access: u32, security: usize) -> isize);
    link!("user32.dll" "system" fn GetProcessWindowStation() -> isize);
    link!("user32.dll" "system" fn SetProcessWindowStation(station: isize) -> i32);
    link!("user32.dll" "system" fn SetThreadDesktop(desktop: isize) -> i32);
    link!("user32.dll" "system" fn GetUserObjectInformationW(object: isize, index: i32, out: *mut u16, bytes: u32, needed: *mut u32) -> i32);

    /// Moves this process away from the desktop of the user, into a window station with another
    /// clipboard.
    pub fn leave_desktop() {
        let name = || unsafe {
            let (mut text, mut len) = ([0; 256], 0);
            assert!(GetUserObjectInformationW(GetProcessWindowStation(), 2, text.as_mut_ptr(), 512, &mut len) != 0);
            String::from_utf16_lossy(&text[..len as usize / 2])
        };
        unsafe {
            let station = CreateWindowStationW(PCWSTR::null(), 0, 0x37f, 0);
            assert!(station != 0 && SetProcessWindowStation(station) != 0, "{}", Error::from_thread());
            // Other processes that do this get the same station.
            let desktop = HSTRING::from(format!("test {}", std::process::id()));
            let desktop = CreateDesktopW(PCWSTR(desktop.as_ptr()), 0, 0, 0, 0x1ff, 0);
            assert!(desktop != 0 && SetThreadDesktop(desktop) != 0, "{}", Error::from_thread());
            assert!(!name().to_lowercase().starts_with("winsta0"), "still at the clipboard of the user");
        }
    }

    /// What another program gets. `None` if the clipboard doesn't have this format.
    fn paste(format: u32) -> Option<Vec<u8>> {
        open(HWND::default(), || unsafe {
            let memory = HGLOBAL(GetClipboardData(format)?.0);
            let p = GlobalLock(memory) as *const u8;
            let bytes = std::slice::from_raw_parts(p, GlobalSize(memory)).to_vec();
            let _ = GlobalUnlock(memory);
            Ok(bytes)
        })
        .ok()
    }

    /// Runs in a process of its own, because the window station belongs to the process.
    #[test]
    fn separate_clipboard() {
        if std::env::var_os("MELLOWCAP_CLIP_TEST").is_none() {
            return;
        }
        leave_desktop();
        let [bitmap, file] = formats();
        let picture = |alpha: u8| {
            let data = (0..64 * 9 * 4).map(|i| if i % 4 == 3 { alpha } else { (i * 7) as u8 }).collect();
            Image { width: 64, height: 9, data, hdr: None }
        };
        for alpha in [255, 100] {
            let img = Arc::new(picture(alpha));
            let png = to_png(&*img);
            let first = offer(img.clone(), true);
            assert!(first.copied());
            let number = unsafe { GetClipboardSequenceNumber() };
            // Before it is compressed.
            let dib = paste(bitmap).unwrap();
            assert_eq!(dib.len(), 40 + img.data.len());
            let last = &img.data[8 * 64 * 4..][..4];
            assert_eq!(dib[43], 255);
            if alpha == 255 {
                assert_eq!(dib[40..44], *last);
            }
            // From the file. Copying again discards the bitmap that is there now.
            let second = offer(img.clone(), true);
            second.compress();
            settle();
            assert!(second.copied() && Arc::strong_count(&img) == 2, "the picture is still in memory");
            assert!(paste(bitmap).unwrap() == dib, "the bitmap changed");
            assert!(paste(file).unwrap().starts_with(&png));
            assert!(unsafe { GetClipboardSequenceNumber() } > number);
        }
        // Nobody has asked for this one when the process ends.
        let img = Arc::new(picture(255));
        let last = offer(img.clone(), false);
        assert!(last.copied());
        close();
        for name in [w!("CanIncludeInClipboardHistory"), w!("CanUploadToCloudClipboard")] {
            assert_eq!(paste(unsafe { RegisterClipboardFormatW(name) }).unwrap()[..4], [0; 4]);
        }
        assert!(paste(file).unwrap().starts_with(&to_png(&*img)));
        assert_eq!(paste(bitmap).unwrap()[40..44], img.data[8 * 64 * 4..][..4]);
        println!("everything pasted");
    }

    #[test]
    fn pictures_are_made_on_request() {
        let mut test = std::process::Command::new(std::env::current_exe().unwrap());
        test.args(["clip::tests::separate_clipboard", "--exact", "--nocapture"]).env("MELLOWCAP_CLIP_TEST", "1");
        let out = test.output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
        assert!(text.contains("everything pasted"), "{text}");
    }

    #[test]
    fn bitmap_is_bottom_up_and_flattens_alpha() {
        let img = Image { width: 1, height: 2, data: vec![1, 2, 3, 255, 0, 0, 0, 0], hdr: None };
        for dib in [dib_from_picture(&img), dib_from_png(&to_png(&img))] {
            let dib = dib.unwrap();
            let bytes = unsafe { std::slice::from_raw_parts(GlobalLock(dib.0) as *const u8, 48) };
            assert_eq!(bytes[40..], [255, 255, 255, 255, 1, 2, 3, 255]);
        }
    }
}
