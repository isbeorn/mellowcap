//! Clipboard, toasts, OCR, sharing and other hand-offs to Windows.

use crate::clip::{Global, set_clipboard};
use crate::image::{Image, rows};
use crate::settings::tr;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::*};
use std::time::{Duration, Instant};
use windows::ApplicationModel::DataTransfer::*;
use windows::Data::Xml::Dom::XmlDocument;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Imaging::{BitmapBufferAccessMode, BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::{IStorageItem, StorageFile};
use windows::UI::Notifications::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmFlush, DwmGetWindowAttribute};
use windows::Win32::System::Com::*;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Ole::*;
use windows::Win32::System::Threading::*;
use windows::Win32::System::WinRT::IMemoryBufferByteAccess;
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

pub const AUMID: &str = "Mellowcap.SnippingTool";

pub fn copy_text(owner: HWND, text: &str) -> Result<()> {
    let bytes: Vec<u8> = text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
    set_clipboard(owner, vec![(CF_UNICODETEXT.0 as u32, Some(Global::from(&bytes)?))])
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
    set_clipboard(owner, vec![(CF_HDROP.0 as u32, Some(Global::from(&bytes)?))])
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

#[derive(Clone)]
struct Toast {
    toast: ToastNotification,
    /// False once Windows says that it is gone. Not every version does.
    visible: Arc<AtomicBool>,
    since: Instant,
}

thread_local! {
    /// The last notification.
    static TOAST: RefCell<Option<Toast>> = const { RefCell::new(None) };
}

fn notifier() -> Result<ToastNotifier> {
    ToastNotificationManager::CreateToastNotifierWithId(&AUMID.into())
}

/// What Windows does with notifications at the moment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ToastArea {
    /// The window for them can't be found.
    Unknown,
    /// Windows keeps the window in between, but cloaked or without a height.
    Empty,
    Shown(RECT),
}

pub fn toast_area() -> ToastArea {
    let (mut last, mut area) = (None, ToastArea::Unknown);
    // Limited because the order of the windows can change meanwhile.
    for _ in 0..500 {
        unsafe {
            let Ok(hwnd) = FindWindowExW(None, last, w!("Windows.UI.Core.CoreWindow"), None) else { break };
            last = Some(hwnd);
            if !belongs_to_shell(hwnd) {
                continue;
            }
            area = ToastArea::Empty;
            let (mut cloaked, mut r) = (0u32, RECT::default());
            let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&raw mut cloaked).cast(), 4);
            let _ = GetWindowRect(hwnd, &mut r);
            if cloaked == 0 && r.right > r.left && r.bottom > r.top && IsWindowVisible(hwnd).as_bool() {
                return ToastArea::Shown(r);
            }
        }
    }
    area
}

unsafe fn belongs_to_shell(hwnd: HWND) -> bool {
    unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return false };
        let process = Owned::new(process);
        let (mut name, mut len) = ([0u16; 260], 260);
        QueryFullProcessImageNameW(*process, PROCESS_NAME_WIN32, PWSTR(name.as_mut_ptr()), &mut len).is_ok()
            && String::from_utf16_lossy(&name[..len as usize]).ends_with("\\ShellExperienceHost.exe")
    }
}

/// Whether Windows shows a notification on this part of the desktop.
pub fn toast_covers(area: RECT) -> bool {
    matches!(toast_area(), ToastArea::Shown(r) if crate::capture::intersect(r, area).is_some())
}

/// Whether our last notification can still be on screen or about to appear.
pub fn toast_pending() -> bool {
    // Not every version of Windows says when it is gone.
    let recent = |t: &Toast| t.visible.load(Acquire) && t.since.elapsed().as_secs() < 90;
    TOAST.with_borrow(|t| t.as_ref().is_some_and(recent))
}

/// Removes our last notification if it can still be on screen and waits until it is gone, so
/// that it doesn't end up in a capture. One that is only announced can still slide in, so look
/// again after the capture. Returns false if it stays.
pub fn clear_toast() -> bool {
    let Some(Toast { toast, visible, since }) = TOAST.with_borrow(Clone::clone) else { return true };
    let mut seconds = 5u32;
    let _ = unsafe {
        SystemParametersInfoW(SPI_GETMESSAGEDURATION, 0, Some((&raw mut seconds).cast()), Default::default())
    };
    let (age, usual) = (since.elapsed(), Duration::from_secs(seconds as u64 + 2));
    // Others can hold it up, so look for it a while longer.
    let late = || age < usual + Duration::from_secs(60) && matches!(toast_area(), ToastArea::Shown(_));
    if !visible.load(Acquire) || !(age < usual || late()) {
        return true;
    }
    let start = Instant::now();
    // After its time it is probably another panel of the shell, which stays.
    let limit = if age < usual { 250 } else { 100 };
    let mut calls = 0;
    let gone = loop {
        let waited = start.elapsed();
        // Again now and then, because Windows ignores it for one that is only about to appear.
        if waited.as_millis() >= calls * 20 {
            calls += 1;
            let _ = notifier().and_then(|n| n.Hide(&toast));
        }
        match toast_area() {
            ToastArea::Empty => break true,
            // Windows takes up to 20 ms to remove it.
            ToastArea::Unknown if waited.as_millis() >= 60 => break true,
            ToastArea::Shown(_) if waited.as_millis() >= limit => break false,
            _ => {}
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    // The compositor still has to take it off the screen.
    let _ = unsafe { DwmFlush() };
    gone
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
    let (dismissed, failed) = (visible.clone(), visible.clone());
    toast.Dismissed(&TypedEventHandler::new(move |_, _| {
        dismissed.store(false, Release);
        Ok(())
    }))?;
    toast.Failed(&TypedEventHandler::new(move |_, _| {
        failed.store(false, Release);
        Ok(())
    }))?;
    let notifier = notifier()?;
    // Before it is shown, so that a snip never misses one that is just sliding in.
    TOAST.set(Some(Toast { toast: toast.clone(), visible, since: Instant::now() }));
    notifier.Show(&toast)
}

/// Recognizes text with the OCR languages installed in Windows. Blocks, so call it on a worker.
pub fn recognize_text(img: &Image) -> Result<Vec<String>> {
    let engine = OcrEngine::TryCreateFromUserProfileLanguages()?;
    let max = OcrEngine::MaxImageDimension()?;
    if img.width > max || img.height > max {
        return Err(Error::new(E_INVALIDARG, tr("This region is too large", "Dieser Bereich ist zu groß")));
    }
    // Small UI text is recognized far better at twice its size.
    let double = img.width * 2 <= max && img.height * 2 <= max;
    let (w, h) = if double { (img.width * 2, img.height * 2) } else { img.size() };
    let bmp = SoftwareBitmap::Create(BitmapPixelFormat::Bgra8, w as i32, h as i32)?;
    {
        let lock = bmp.LockBuffer(BitmapBufferAccessMode::Write)?;
        let plane = lock.GetPlaneDescription(0)?;
        let memory = lock.CreateReference()?;
        let (mut p, mut len) = (std::ptr::null_mut(), 0);
        let (first, stride) = (plane.StartIndex as usize, plane.Stride as usize);
        let out = unsafe {
            memory.cast::<IMemoryBufferByteAccess>()?.GetBuffer(&mut p, &mut len)?;
            std::slice::from_raw_parts_mut(p, len as usize)
        };
        let row = w as usize * 4;
        rows(&mut out[first..][..(h as usize - 1) * stride + row], stride, |y, out| {
            if double {
                double_row(img, y, &mut out[..row]);
            } else {
                out[..row].copy_from_slice(&img.data[y * row..][..row]);
            }
        });
        memory.Close()?;
        lock.Close()?;
    }
    let result = engine.RecognizeAsync(&bmp)?.join()?;
    Ok(result.Lines()?.into_iter().filter_map(|l| l.Text().ok()).map(|t| t.to_string()).collect())
}

/// Row `y` of the picture at twice its size, bilinear with weights of 1/4 and 3/4.
fn double_row(img: &Image, y: usize, out: &mut [u8]) {
    let near = |v: usize, max: u32| ((v as isize - 1).div_euclid(2).max(0) as usize, v.div_ceil(2).min(max as usize - 1));
    let weight = |v: usize| if v & 1 == 1 { 1 } else { 3 };
    let ((top, bottom), fy) = (near(y, img.height), weight(y));
    let (a, b) = (&img.data[top * img.stride()..][..img.stride()], &img.data[bottom * img.stride()..][..img.stride()]);
    for (x, o) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let ((left, right), fx) = (near(x, img.width), weight(x));
        for (c, o) in o.iter_mut().enumerate() {
            let mix = |row: &[u8]| row[left * 4 + c] as u32 * (4 - fx) + row[right * 4 + c] as u32 * fx;
            *o = ((mix(a) * (4 - fy) + mix(b) * fy + 8) / 16) as u8;
        }
    }
}

pub fn open_with_shell(target: &str, args: &str, verb: PCWSTR) {
    unsafe { ShellExecuteW(None, verb, &HSTRING::from(target), &HSTRING::from(args), None, SW_SHOWNORMAL) };
}

pub fn open_folder(path: &Path) {
    let _ = std::fs::create_dir_all(path);
    open_with_shell(&path.to_string_lossy(), "", w!("open"));
}

/// Moves files to the Recycle Bin. Windows only asks if a drive has none. Returns false if the
/// user says no then.
pub fn recycle(owner: HWND, files: &[PathBuf]) -> Result<bool> {
    if files.is_empty() {
        return Ok(true);
    }
    unsafe {
        let operation: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL)?;
        operation.SetOwnerWindow(owner)?;
        operation.SetOperationFlags(
            FOFX_RECYCLEONDELETE
                | FOFX_ADDUNDORECORD
                | FOFX_EARLYFAILURE
                | FOF_NOCONFIRMATION
                | FOF_WANTNUKEWARNING
                | FOF_SILENT
                | FOF_NOERRORUI,
        )?;
        for f in files {
            let item: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(f.as_path()), None)?;
            operation.DeleteItem(&item, None)?;
        }
        match operation.PerformOperations() {
            Err(e) if e.code() == COPYENGINE_E_USER_CANCELLED => Ok(false),
            Err(e) => Err(e),
            Ok(()) => Ok(!operation.GetAnyOperationsAborted()?.as_bool()),
        }
    }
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
}

#[test]
fn doubled_rows_are_bilinear() {
    let (w, h) = (7u32, 5u32);
    let img = Image { width: w, height: h, data: (0..w * h * 4).map(|i| (i * 7919 % 253) as u8).collect(), hdr: None };
    for y in 0..h as i32 * 2 {
        let mut row = vec![0; w as usize * 8];
        double_row(&img, y as usize, &mut row);
        for x in 0..w as i32 * 2 {
            // Position in the original, in quarters of a pixel from the centre of the first one.
            let at = |v: i32, max: u32, c: i32| if (v * 2 - 1).div_euclid(4) + c < 0 { 0 } else { ((v * 2 - 1).div_euclid(4) + c).min(max as i32 - 1) as u32 };
            let part = |v: i32| (v * 2 - 1).rem_euclid(4);
            for c in 0..4 {
                let p = |i, j| img.pixel(at(x, w, i), at(y, h, j))[c] as i32;
                let top = p(0, 0) * (4 - part(x)) + p(1, 0) * part(x);
                let bottom = p(0, 1) * (4 - part(x)) + p(1, 1) * part(x);
                let want = (top * (4 - part(y)) + bottom * part(y) + 8) / 16;
                assert_eq!(row[x as usize * 4 + c] as i32, want, "{x},{y}");
            }
        }
    }
}
