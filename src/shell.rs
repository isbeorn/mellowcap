//! Clipboard, toasts, OCR, sharing and other hand-offs to Windows.

use crate::image::{Image, rows};
use crate::settings::tr;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::*};
use windows::ApplicationModel::DataTransfer::*;
use windows::Data::Xml::Dom::XmlDocument;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::{IStorageItem, StorageFile};
use windows::UI::Notifications::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Ole::*;
use windows::Win32::System::WinRT::IBufferByteAccess;
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

pub const AUMID: &str = "Mellowcap.SnippingTool";

/// Memory for the clipboard, which takes it over.
struct Global(HGLOBAL);

unsafe impl Send for Global {}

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

    fn from(bytes: &[u8]) -> Result<Self> {
        Self::new(bytes.len(), |out| out.copy_from_slice(bytes))
    }
}

impl Drop for Global {
    fn drop(&mut self) {
        let _ = unsafe { GlobalFree(Some(self.0)) };
    }
}

fn set_clipboard(owner: HWND, formats: Vec<(u32, Global)>) -> Result<()> {
    unsafe {
        // Another application may hold the clipboard for a moment.
        let mut tries = 0;
        while let Err(e) = OpenClipboard(Some(owner)) {
            tries += 1;
            if tries > 40 {
                return Err(e);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let result = (|| {
            EmptyClipboard()?;
            for (format, memory) in formats {
                SetClipboardData(format, Some(HANDLE(memory.0.0)))?;
                std::mem::forget(memory);
            }
            Ok(())
        })();
        let _ = CloseClipboard();
        result
    }
}

/// Bottom-up 32-bit DIB. Transparent areas become white because DIB consumers ignore alpha.
fn write_dib(img: &Image, out: &mut [u8]) {
    let header = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: img.width as i32,
        biHeight: img.height as i32,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        biSizeImage: img.data.len() as u32,
        ..Default::default()
    };
    let (head, pixels) = out.split_at_mut(size_of::<BITMAPINFOHEADER>());
    head.copy_from_slice(unsafe { std::slice::from_raw_parts((&raw const header).cast(), size_of::<BITMAPINFOHEADER>()) });
    let opaque = img.is_opaque();
    rows(pixels, img.stride(), |y, out| {
        let row = &img.data[(img.height as usize - 1 - y) * img.stride()..][..img.stride()];
        if opaque {
            return out.copy_from_slice(row);
        }
        for (o, p) in out.chunks_exact_mut(4).zip(row.chunks_exact(4)) {
            let a = p[3] as u32;
            let mix = |c: u8| ((c as u32 * a + 255 * (255 - a) + 127) / 255) as u8;
            o.copy_from_slice(&[mix(p[0]), mix(p[1]), mix(p[2]), 255]);
        }
    });
}

fn dib_size(img: &Image) -> usize {
    size_of::<BITMAPINFOHEADER>() + img.data.len()
}

/// Clipboard data prepared off the UI thread.
pub struct ClipImage {
    dib: Result<Global>,
    png: Result<Global>,
}

impl ClipImage {
    /// Also returns the PNG file, which doesn't have to be compressed again for saving.
    pub fn new(img: &Image) -> (Self, Vec<u8>) {
        std::thread::scope(|s| {
            let dib = s.spawn(|| Global::new(dib_size(img), |out| write_dib(img, out)));
            let png = img.to_png();
            (Self { dib: dib.join().expect("bitmap"), png: Global::from(&png) }, png)
        })
    }
}

/// `keep` is false for copies the user didn't ask for. They stay out of the clipboard history
/// and of the clipboard that Windows shares between devices.
pub fn copy_image(owner: HWND, clip: ClipImage, keep: bool) -> Result<()> {
    let format = |name| unsafe { RegisterClipboardFormatW(name) };
    let mut formats = vec![(CF_DIB.0 as u32, clip.dib?), (format(w!("PNG")), clip.png?)];
    if !keep {
        formats.push((format(w!("CanIncludeInClipboardHistory")), Global::from(&[0; 4])?));
        formats.push((format(w!("CanUploadToCloudClipboard")), Global::from(&[0; 4])?));
    }
    set_clipboard(owner, formats)
}

pub fn copy_text(owner: HWND, text: &str) -> Result<()> {
    let bytes: Vec<u8> = text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
    set_clipboard(owner, vec![(CF_UNICODETEXT.0 as u32, Global::from(&bytes)?)])
}

pub fn clipboard_text(owner: HWND) -> Option<String> {
    unsafe {
        OpenClipboard(Some(owner)).ok()?;
        let text = GetClipboardData(CF_UNICODETEXT.0 as u32).ok().and_then(|h| {
            let h = HGLOBAL(h.0);
            let p = GlobalLock(h) as *const u16;
            if p.is_null() {
                return None;
            }
            let max = GlobalSize(h) / 2;
            let slice = std::slice::from_raw_parts(p, max);
            let len = slice.iter().position(|&c| c == 0).unwrap_or(max);
            let s = String::from_utf16_lossy(&slice[..len]);
            let _ = GlobalUnlock(h);
            Some(s)
        });
        let _ = CloseClipboard();
        text
    }
}

pub fn copy_file(owner: HWND, path: &Path) -> Result<()> {
    let header = DROPFILES { pFiles: size_of::<DROPFILES>() as u32, fWide: true.into(), ..Default::default() };
    let mut bytes =
        unsafe { std::slice::from_raw_parts((&raw const header).cast::<u8>(), size_of::<DROPFILES>()) }.to_vec();
    bytes.extend(path.to_string_lossy().encode_utf16().chain([0, 0]).flat_map(u16::to_le_bytes));
    set_clipboard(owner, vec![(CF_HDROP.0 as u32, Global::from(&bytes)?)])
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

pub fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let hex = (b[i] == b'%').then(|| b.get(i + 1..i + 3)).flatten();
        match hex.and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok()) {
            Some(v) => {
                out.push(v);
                i += 3;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

thread_local! {
    /// The last notification and whether it can still be on screen.
    static TOAST: RefCell<Option<(ToastNotification, Arc<AtomicBool>)>> = const { RefCell::new(None) };
}

fn notifier() -> Result<ToastNotifier> {
    ToastNotificationManager::CreateToastNotifierWithId(&AUMID.into())
}

/// Removes our last notification if it is still on screen, so it doesn't end up in a capture.
/// Returns true if there was one. Windows needs a moment to remove it.
pub fn hide_toast() -> bool {
    TOAST.take().is_some_and(|(toast, visible)| {
        visible.load(Acquire) && notifier().and_then(|n| n.Hide(&toast)).is_ok()
    })
}

/// Shows a notification. Clicking it opens `open` in the editor, also after a restart, because
/// it activates through the `mellowcap:` protocol.
pub fn toast(title: &str, body: &str, open: Option<&Path>, image: bool, button: Option<&str>) -> Result<()> {
    let path = open.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let launch = if open.is_some() { format!("mellowcap:open?file={}", url_encode(&path)) } else { "mellowcap:".into() };
    let mut xml = format!(
        r#"<toast activationType="protocol" launch="{launch}"><visual><binding template="ToastGeneric"><text>{}</text><text>{}</text>"#,
        xml_escape(title),
        xml_escape(body)
    );
    if image {
        xml += &format!(r#"<image src="file:///{}"/>"#, xml_escape(&path.replace('\\', "/")));
    }
    xml += "</binding></visual>";
    if let Some(label) = button {
        xml += &format!(
            r#"<actions><action content="{}" activationType="protocol" arguments="{launch}"/></actions>"#,
            xml_escape(label)
        );
    }
    xml += r#"<audio silent="true"/></toast>"#;
    let doc = XmlDocument::new()?;
    doc.LoadXml(&xml.into())?;
    let toast = ToastNotification::CreateToastNotification(&doc)?;
    toast.SetTag(h!("snip"))?;
    let visible = Arc::new(AtomicBool::new(true));
    let shown = visible.clone();
    toast.Dismissed(&TypedEventHandler::new(move |_, _| {
        shown.store(false, Release);
        Ok(())
    }))?;
    notifier()?.Show(&toast)?;
    TOAST.set(Some((toast, visible)));
    Ok(())
}

/// Recognizes text with the OCR languages installed in Windows. Blocks, so call it on a worker.
pub fn recognize_text(img: &Image) -> Result<Vec<String>> {
    let engine = OcrEngine::TryCreateFromUserProfileLanguages()?;
    let max = OcrEngine::MaxImageDimension()?;
    if img.width > max || img.height > max {
        return Err(Error::new(E_INVALIDARG, tr("This region is too large", "Dieser Bereich ist zu groß")));
    }
    // Small UI text is recognized far better at twice its size.
    let img = if img.width * 2 <= max && img.height * 2 <= max { &double(img) } else { img };
    let buffer = windows::Storage::Streams::Buffer::Create(img.data.len() as u32)?;
    buffer.SetLength(img.data.len() as u32)?;
    unsafe {
        let p = buffer.cast::<IBufferByteAccess>()?.Buffer()?;
        std::ptr::copy_nonoverlapping(img.data.as_ptr(), p, img.data.len());
    }
    let bmp =
        SoftwareBitmap::CreateCopyFromBuffer(&buffer, BitmapPixelFormat::Bgra8, img.width as i32, img.height as i32)?;
    let result = engine.RecognizeAsync(&bmp)?.join()?;
    Ok(result.Lines()?.into_iter().filter_map(|l| l.Text().ok()).map(|t| t.to_string()).collect())
}

fn double(img: &Image) -> Image {
    let mut out = Image::new(img.width * 2, img.height * 2);
    let (sw, sh) = (img.width as i32, img.height as i32);
    for y in 0..out.height as i32 {
        for x in 0..out.width as i32 {
            // Bilinear with weights 1/4 and 3/4.
            let (x0, y0) = ((x - 1).div_euclid(2), (y - 1).div_euclid(2));
            let (fx, fy) = (if x & 1 == 1 { 1 } else { 3 }, if y & 1 == 1 { 1 } else { 3 });
            let px = |dx: i32, dy: i32| {
                let (x, y) = ((x0 + dx).clamp(0, sw - 1) as usize, (y0 + dy).clamp(0, sh - 1) as usize);
                (y * sw as usize + x) * 4
            };
            let at = [px(0, 0), px(1, 0), px(0, 1), px(1, 1)];
            let w = [(4 - fx) * (4 - fy), fx * (4 - fy), (4 - fx) * fy, fx * fy];
            let o = (y as usize * out.width as usize + x as usize) * 4;
            for c in 0..4 {
                let sum: i32 = (0..4).map(|i| img.data[at[i] + c] as i32 * w[i]).sum();
                out.data[o + c] = ((sum + 8) / 16) as u8;
            }
        }
    }
    out
}

pub fn open_with_shell(target: &str, args: &str, verb: PCWSTR) {
    unsafe { ShellExecuteW(None, verb, &HSTRING::from(target), &HSTRING::from(args), None, SW_SHOWNORMAL) };
}

pub fn open_folder(path: &Path) {
    let _ = std::fs::create_dir_all(path);
    open_with_shell(&path.to_string_lossy(), "", w!("open"));
}

/// Runs a file dialog. Returns `None` when cancelled.
pub enum Dialog<'a> {
    Open { filters: &'a [(&'a str, &'a str)] },
    Save { filters: &'a [(&'a str, &'a str)], folder: PathBuf, name: String, ext: &'a str },
    Folder,
}

pub fn file_dialog(owner: HWND, kind: Dialog) -> Option<PathBuf> {
    let set_filters = |d: &IFileDialog, filters: &[(&str, &str)]| unsafe {
        let text: Vec<(HSTRING, HSTRING)> = filters.iter().map(|(n, s)| ((*n).into(), (*s).into())).collect();
        let specs: Vec<COMDLG_FILTERSPEC> = text
            .iter()
            .map(|(n, s)| COMDLG_FILTERSPEC { pszName: PCWSTR(n.as_ptr()), pszSpec: PCWSTR(s.as_ptr()) })
            .collect();
        d.SetFileTypes(&specs)
    };
    unsafe {
        let class = if matches!(kind, Dialog::Save { .. }) { FileSaveDialog } else { FileOpenDialog };
        let d: IFileDialog = CoCreateInstance(&class, None, CLSCTX_INPROC_SERVER).ok()?;
        match kind {
            Dialog::Open { filters } => set_filters(&d, filters).ok()?,
            Dialog::Save { filters, folder, name, ext } => {
                set_filters(&d, filters).ok()?;
                let _ = d.SetDefaultExtension(&HSTRING::from(ext));
                let _ = d.SetFileName(&HSTRING::from(name));
                if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(folder.as_path()), None) {
                    let _ = d.SetFolder(&item);
                }
            }
            Dialog::Folder => d.SetOptions(d.GetOptions().ok()? | FOS_PICKFOLDERS).ok()?,
        }
        d.Show(Some(owner)).ok()?;
        let name = d.GetResult().ok()?.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path = name.to_hstring().to_os_string();
        CoTaskMemFree(Some(name.0.cast()));
        Some(path.into())
    }
}

/// WinRT storage files are agile, which the bindings do not express.
struct Agile(StorageFile);
unsafe impl Send for Agile {}
unsafe impl Sync for Agile {}

/// Opens the Windows share sheet for a file.
pub fn share(hwnd: HWND, path: &Path, title: &str) -> Result<()> {
    let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(path))?.join()?;
    let interop = factory::<DataTransferManager, IDataTransferManagerInterop>()?;
    let manager: DataTransferManager = unsafe { interop.GetForWindow(hwnd)? };
    let title = HSTRING::from(title);
    let file = Agile(file);
    let token = std::sync::Arc::new(std::sync::Mutex::new(0i64));
    let token2 = token.clone();
    *token.lock().unwrap() = manager.DataRequested(&TypedEventHandler::<DataTransferManager, DataRequestedEventArgs>::new(
        move |sender, args| {
            let Some(args) = args.as_ref() else { return Ok(()) };
            let data = args.Request()?.Data()?;
            data.Properties()?.SetTitle(&title)?;
            let file: &Agile = &file;
            let items: Vec<Option<IStorageItem>> = vec![Some(file.0.cast()?)];
            data.SetStorageItemsReadOnly(&windows_collections::IIterable::<IStorageItem>::from(items))?;
            if let Some(m) = sender.as_ref() {
                m.RemoveDataRequested(*token2.lock().unwrap())?;
            }
            Ok(())
        },
    ))?;
    unsafe { interop.ShowShareUIForWindow(hwnd) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_round_trip() {
        let s = "C:\\Bilder\\Größe & Maß 100%.png";
        assert_eq!(url_decode(&url_encode(s)), s);
        assert_eq!(url_decode("100%"), "100%");
    }

    #[test]
    fn dib_is_bottom_up_and_flattens_alpha() {
        let img = Image { width: 1, height: 2, data: vec![1, 2, 3, 255, 0, 0, 0, 0], hdr: None };
        let mut dib = vec![0; dib_size(&img)];
        write_dib(&img, &mut dib);
        assert_eq!(&dib[40..], &[255, 255, 255, 255, 1, 2, 3, 255]);
    }
}
