//! Screen recording: Windows.Graphics.Capture -> HDR to SDR conversion on the GPU -> NV12 ->
//! H.264/AAC in MP4. HDR recordings go through P010 to HEVC or AV1 instead. Runs entirely on
//! its own threads and its own D3D device.

use crate::capture::{capture_session, frame_texture};
use crate::gpu::{Source, Target, ToneMapper, create_device, srv};
use crate::overlay::RecordRequest;
use crate::settings::tr;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering::*};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::Direct3D11CaptureFrame;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Performance::*;
use windows::Win32::System::Threading::*;
use windows::core::*;

const FPS: u32 = 60;
/// Media Foundation time unit: 100 ns.
const SECOND: i64 = 10_000_000;
const RATE: i64 = 48_000;
/// Time from one frame to the next.
const STEP: i64 = SECOND / FPS as i64;

/// Wakes the threads of a recording when it is time to stop.
pub struct Signal(HANDLE);

unsafe impl Send for Signal {}
unsafe impl Sync for Signal {}

impl Default for Signal {
    fn default() -> Self {
        Self(unsafe { CreateEventW(None, true, false, None) }.expect("event"))
    }
}

impl Drop for Signal {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

impl Signal {
    pub fn set(&self) {
        let _ = unsafe { SetEvent(self.0) };
    }

    fn is_set(&self) -> bool {
        self.wait(0)
    }

    /// Returns early and with true once the signal is set.
    fn wait(&self, ms: u32) -> bool {
        unsafe { WaitForSingleObject(self.0, ms) == WAIT_OBJECT_0 }
    }
}

/// How often the capture delivers frames at most. If every second or third refresh gives the
/// right rate, Windows can skip the others, which spares the graphics card many copies. With a
/// full step it would lose frames that come a moment early. Otherwise `Pace` needs all of them.
fn update_interval(refresh_rate: Option<u32>) -> i64 {
    match refresh_rate.map(|r| (r + 1) % FPS) {
        Some(0..=1) => STEP * 3 / 4,
        _ => SECOND / 1000,
    }
}

/// Picks the frames to record, because the screen may refresh faster than `FPS`.
#[derive(Default)]
struct Pace {
    due: i64,
}

impl Pace {
    /// Frames may come a little early. Too much tolerance would let additional ones through.
    fn accepts(&self, time: i64) -> bool {
        time >= self.due - STEP / 5
    }

    /// The next frame is due one step after the last one was, not after it came, so that
    /// delays don't add up. After a gap it starts anew.
    fn advance(&mut self, time: i64) {
        self.due = (self.due + STEP).max(time + STEP * 3 / 4);
    }
}

/// Recording time without pauses, readable from any thread.
#[derive(Default)]
pub struct Clock {
    start: AtomicI64,
    paused_total: AtomicI64,
    paused_at: AtomicI64,
}

fn qpc() -> i64 {
    let (mut t, mut f) = (0, 0);
    unsafe {
        let _ = QueryPerformanceCounter(&mut t);
        let _ = QueryPerformanceFrequency(&mut f);
    }
    (t as i128 * SECOND as i128 / f.max(1) as i128) as i64
}

impl Clock {
    /// Starts with a frame that the screen showed at `time`.
    fn begin(&self, time: i64) {
        // A still screen may deliver an old one.
        self.start.store(time.clamp(qpc() - STEP, qpc()), Release);
    }

    /// `None` until the first frame arrived.
    pub fn now(&self) -> Option<i64> {
        let start = self.start.load(Acquire);
        let paused_at = self.paused_at.load(Acquire);
        let t = if paused_at != 0 { paused_at } else { qpc() };
        (start != 0).then(|| self.at(t))
    }

    /// Recording time of a moment on the system clock.
    fn at(&self, time: i64) -> i64 {
        (time - self.start.load(Acquire) - self.paused_total.load(Acquire)).max(0)
    }

    pub fn is_paused(&self) -> bool {
        self.paused_at.load(Acquire) != 0
    }

    pub fn set_paused(&self, on: bool) {
        if on && !self.is_paused() {
            self.paused_at.store(qpc(), Release);
        } else if !on && self.is_paused() {
            let began = self.paused_at.load(Acquire);
            self.paused_total.fetch_add(qpc() - began, AcqRel);
            self.paused_at.store(0, Release);
        }
    }
}

#[derive(Default)]
pub struct Shared {
    pub stop: Signal,
    pub discard: AtomicBool,
    pub mic: AtomicBool,
    pub audio: AtomicBool,
    pub clock: Clock,
}

type Finished = Box<dyn FnOnce(std::result::Result<Option<PathBuf>, String>) + Send>;

/// Starts recording. `finished` runs on the recording thread.
pub fn start(request: RecordRequest, path: PathBuf, finished: Finished) -> Arc<Shared> {
    let shared = Arc::new(Shared::default());
    shared.mic.store(request.mic, Relaxed);
    shared.audio.store(request.audio, Relaxed);
    let handle = shared.clone();
    // Monitor holds COM pointers of free-threaded DXGI objects.
    struct Job(RecordRequest);
    unsafe impl Send for Job {}
    let job = Job(request);
    let work = crate::app::Work::begin();
    std::thread::spawn(move || {
        let _work = work;
        let job = job;
        let result = unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
            MFStartup(MF_VERSION, MFSTARTUP_FULL).and_then(|_| {
                let r = record(&job.0, &path, &shared);
                let _ = MFShutdown();
                r
            })
        };
        let keep = result.is_ok() && !shared.discard.load(Acquire);
        if !keep {
            let _ = std::fs::remove_file(&path);
        }
        finished(result.map(|_| keep.then_some(path)).map_err(|e| e.to_string()));
    });
    handle
}

struct Writer {
    sink: IMFSinkWriter,
    video: u32,
    audio: u32,
    input: IMFMediaType,
}

/// Largest side a hardware H.264 encoder accepts.
const MAX_SIDE: u32 = 4096;

fn output_size(w: u32, h: u32) -> (u32, u32) {
    let f = (MAX_SIDE as f64 / w.max(h) as f64).min(1.0);
    let even = |v: u32| ((v as f64 * f) as u32 & !1).max(2);
    (even(w), even(h))
}

/// Upper limit in bits per second. Quiet content needs far less and the file stays small.
pub fn bitrate(w: u32, h: u32) -> u32 {
    (w as u64 * h as u64 * FPS as u64 / 9).clamp(4_000_000, 60_000_000) as u32
}

fn pack(hi: u32, lo: u32) -> u64 {
    (hi as u64) << 32 | lo as u64
}

#[derive(Clone, Copy)]
struct Codec {
    name: &'static str,
    format: GUID,
    profile: u32,
    hdr: bool,
    hardware: bool,
}

const H264: Codec = Codec {
    name: "H.264",
    format: MFVideoFormat_H264,
    profile: eAVEncH264VProfile_High.0 as u32,
    hdr: false,
    hardware: true,
};
const HEVC: Codec = Codec {
    name: "HEVC",
    format: MFVideoFormat_HEVC,
    profile: eAVEncH265VProfile_Main_420_10.0 as u32,
    hdr: true,
    hardware: true,
};
const AV1: Codec = Codec {
    name: "AV1",
    format: MFVideoFormat_AV1,
    profile: eAVEncAV1VProfile_Main_420_10.0 as u32,
    hdr: true,
    hardware: true,
};

/// Codecs in the order to try.
fn codecs(hdr: bool) -> Vec<Codec> {
    let mut list = Vec::new();
    if hdr {
        // HEVC plays on more devices. Windows may lack its decoder though, and then we could
        // not show the recording.
        list.extend(if !can_decode(&HEVC.format) && can_decode(&AV1.format) { [AV1, HEVC] } else { [HEVC, AV1] });
    }
    // Hardware encoders reject some sizes, e.g. very small ones. Software then takes over.
    list.extend([H264, Codec { hardware: false, ..H264 }]);
    list
}

fn can_decode(format: &GUID) -> bool {
    let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: *format };
    let (mut list, mut n) = (std::ptr::null_mut(), 0);
    unsafe {
        if MFTEnumEx(MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_ALL, Some(&input), None, &mut list, &mut n).is_err() {
            return false;
        }
        for i in 0..n as usize {
            drop(list.add(i).read());
        }
        CoTaskMemFree(Some(list.cast()));
    }
    n > 0
}

fn create_writer(path: &Path, manager: &IMFDXGIDeviceManager, w: u32, h: u32, codec: &Codec) -> Result<Writer> {
    unsafe {
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 4)?;
        let attrs = attrs.unwrap();
        attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, codec.hardware as u32)?;
        attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)?;
        attrs.SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, manager)?;
        let sink = MFCreateSinkWriterFromURL(&HSTRING::from(path), None, &attrs)?;

        let video_type = |subtype: &GUID| -> Result<IMFMediaType> {
            let t = MFCreateMediaType()?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
            t.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h))?;
            t.SetUINT64(&MF_MT_FRAME_RATE, pack(FPS, 1))?;
            t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
            t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            // What the shader produces.
            let (matrix, primaries, transfer) = if codec.hdr {
                (MFVideoTransferMatrix_BT2020_10, MFVideoPrimaries_BT2020, MFVideoTransFunc_2084)
            } else {
                (MFVideoTransferMatrix_BT709, MFVideoPrimaries_BT709, MFVideoTransFunc_709)
            };
            t.SetUINT32(&MF_MT_YUV_MATRIX, matrix.0 as u32)?;
            t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, primaries.0 as u32)?;
            t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, transfer.0 as u32)?;
            t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
            Ok(t)
        };
        let out = video_type(&codec.format)?;
        out.SetUINT32(&MF_MT_AVG_BITRATE, bitrate(w, h))?;
        out.SetUINT32(&MF_MT_MPEG2_PROFILE, codec.profile)?;
        let video = sink.AddStream(&out)?;
        let input = video_type(if codec.hdr { &MFVideoFormat_P010 } else { &MFVideoFormat_NV12 })?;
        // Spends the bits where the picture needs them. By default, encoders waste many on simple
        // pictures, and the quality drops with every key frame.
        let mut encoding = None;
        MFCreateAttributes(&mut encoding, 1)?;
        let encoding = encoding.unwrap();
        let mode = eAVEncCommonRateControlMode_UnconstrainedVBR.0 as u32;
        encoding.SetUINT32(&CODECAPI_AVEncCommonRateControlMode, mode)?;
        sink.SetInputMediaType(video, &input, &encoding).or_else(|_| sink.SetInputMediaType(video, &input, None))?;

        let audio_type = |subtype: &GUID, bytes: u32| -> Result<IMFMediaType> {
            let t = MFCreateMediaType()?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
            t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE as u32)?;
            t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
            t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            t.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bytes)?;
            Ok(t)
        };
        let audio = sink.AddStream(&audio_type(&MFAudioFormat_AAC, 24_000)?)?;
        let pcm = audio_type(&MFAudioFormat_PCM, RATE as u32 * 4)?;
        pcm.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
        sink.SetInputMediaType(audio, &pcm, None)?;
        sink.BeginWriting()?;
        Ok(Writer { sink, video, audio, input })
    }
}

fn record(req: &RecordRequest, path: &Path, shared: &Arc<Shared>) -> Result<()> {
    unsafe {
        let m = &req.monitor;
        let (x, y) = (req.rect.left - m.rect.left, req.rect.top - m.rect.top);
        let (sw, sh) = ((req.rect.right - req.rect.left) as u32, (req.rect.bottom - req.rect.top) as u32);
        let (w, h) = output_size(sw, sh);
        // Trim an odd last row or column instead of rescaling the whole picture.
        let (sw, sh) = if w == sw & !1 && h == sh & !1 { (w, h) } else { (sw, sh) };

        let (d3d, ctx) = create_device(None, true)?;
        let _ = d3d.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
        let tonemapper = ToneMapper::new(&d3d)?;
        let (mut token, mut manager) = (0, None);
        MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
        let manager = manager.unwrap();
        manager.ResetDevice(&d3d, token)?;
        let wants_hdr = req.hdr && m.hdr;
        let mut writer = Err(Error::empty());
        let mut hdr = false;
        for codec in codecs(wants_hdr) {
            hdr = codec.hdr;
            writer = create_writer(path, &manager, w, h, &codec);
            let Err(e) = &writer else { break };
            crate::log!("{} encoder (hardware {}) refused {w}x{h}: {e}", codec.name, codec.hardware);
        }
        let writer = writer?;

        let mut allocator = std::ptr::null_mut();
        MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut allocator)?;
        let allocator = IMFVideoSampleAllocatorEx::from_raw(allocator);
        allocator.SetDirectXManager(&manager)?;
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 2)?;
        let attrs = attrs.unwrap();
        attrs.SetUINT32(&MF_SA_D3D11_BINDFLAGS, (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32)?;
        allocator.InitializeSampleAllocatorEx(4, 24, &attrs, &writer.input)?;

        let (tx, rx) = channel();
        let audio = {
            let shared = shared.clone();
            std::thread::spawn(move || audio_thread(&shared, tx))
        };

        let arrived = CreateEventW(None, false, false, None)?;
        let arrived_raw = arrived.0 as isize;
        let (pool, session) = capture_session(&d3d, m, true, 3)?;
        pool.FrameArrived(&TypedEventHandler::new(move |_, _| {
            let _ = SetEvent(HANDLE(arrived_raw as _));
            Ok(())
        }))?;
        let _ = session.SetMinUpdateInterval(TimeSpan { Duration: update_interval(m.refresh_rate()) });
        session.StartCapture()?;

        let mut encoder = Encoder {
            d3d,
            ctx,
            allocator,
            writer,
            last: None,
            last_time: -SECOND,
            converted: -SECOND,
            pace: Pace::default(),
            audio_frames: 0,
            size: (w, h),
            hdr,
        };
        let mut held: Option<Direct3D11CaptureFrame> = None;
        // The last recorded picture, until the curve for highlights has caught up with it.
        let mut settling: Option<Direct3D11CaptureFrame> = None;
        let mut result = Ok(());
        while !shared.stop.is_set() {
            let clock = &shared.clock;
            WaitForMultipleObjects(&[arrived, shared.stop.0], false, if held.is_some() { 4 } else { 30 });
            result = (|| {
                let write = |encoder: &mut Encoder, frame: &Direct3D11CaptureFrame, time| {
                    let view = srv(&encoder.d3d, &frame_texture(frame)?)?;
                    let source = Source { view: &view, x, y, w: sw, h: sh, white: m.hdr.then_some(m.white) };
                    encoder.write_frame(&tonemapper, source, time)
                };
                while let Ok(frame) = pool.TryGetNextFrame() {
                    held = None;
                    settling = None;
                    if clock.is_paused() {
                        continue;
                    }
                    let shown = frame.SystemRelativeTime()?.Duration;
                    if clock.now().is_none() {
                        clock.begin(shown);
                    }
                    let time = clock.at(shown);
                    if encoder.pace.accepts(time) {
                        write(&mut encoder, &frame, time)?;
                        settling = (m.hdr && !hdr).then_some(frame);
                    } else {
                        held = Some(frame);
                    }
                }
                encoder.write_audio(&rx)?;
                if clock.is_paused() {
                    held = None;
                    settling = None;
                    return Ok(());
                }
                let Some(now) = clock.now() else { return Ok(()) };
                let since = now - encoder.last_time;
                if since >= 2 * STEP && let Some(frame) = held.take() {
                    // Nothing newer came, so this is what the screen shows now.
                    write(&mut encoder, &frame, now)?;
                    settling = (m.hdr && !hdr).then_some(frame);
                    Ok(())
                } else if since > SECOND / 2 {
                    match settling.take() {
                        Some(frame) => write(&mut encoder, &frame, now),
                        None => encoder.repeat(now),
                    }
                } else {
                    Ok(())
                }
            })();
            if result.is_err() {
                break;
            }
        }
        let _ = session.Close();
        let _ = pool.Close();
        shared.stop.set();
        let _ = audio.join();
        let _ = CloseHandle(arrived);
        result?;
        encoder.write_audio(&rx)?;
        let end = shared.clock.now().ok_or_else(|| Error::new(E_FAIL, "no frame was captured"))?;
        encoder.repeat(end)?;
        encoder.writer.sink.Finalize()?;
        if hdr {
            let _ = crate::hdr::write_white(path, m.white);
        }
        if wants_hdr && !hdr {
            crate::app::run_on_ui(|| {
                crate::hud::banner(tr("Recorded in SDR, this PC can't encode HDR", "In SDR aufgezeichnet, dieser PC kann kein HDR kodieren"))
            });
        }
        Ok(())
    }
}

struct Encoder {
    d3d: ID3D11Device,
    ctx: ID3D11DeviceContext,
    allocator: IMFVideoSampleAllocatorEx,
    writer: Writer,
    last: Option<IMFSample>,
    last_time: i64,
    /// Time of the last picture that did not only repeat another one.
    converted: i64,
    pace: Pace,
    audio_frames: i64,
    size: (u32, u32),
    hdr: bool,
}

impl Encoder {
    fn allocate(&self) -> Result<IMFSample> {
        for _ in 0..500 {
            match unsafe { self.allocator.AllocateSample() } {
                Err(e) if e.code() == MF_E_SAMPLEALLOCATOR_EMPTY => std::thread::sleep(Duration::from_millis(2)),
                other => return other,
            }
        }
        Err(Error::new(E_FAIL, "the video encoder stopped responding"))
    }

    fn texture(sample: &IMFSample) -> Result<(ID3D11Texture2D, u32)> {
        unsafe {
            let buffer: IMFDXGIBuffer = sample.GetBufferByIndex(0)?.cast()?;
            let mut tex = std::ptr::null_mut();
            buffer.GetResource(&ID3D11Texture2D::IID, &mut tex)?;
            Ok((ID3D11Texture2D::from_raw(tex), buffer.GetSubresourceIndex()?))
        }
    }

    fn write_frame(&mut self, tonemapper: &ToneMapper, source: Source, time: i64) -> Result<()> {
        unsafe {
            let sample = self.allocate()?;
            let (tex, slice) = Self::texture(&sample)?;
            let plane = |format| {
                let desc = D3D11_RENDER_TARGET_VIEW_DESC {
                    Format: format,
                    ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2DARRAY,
                    Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 {
                        Texture2DArray: D3D11_TEX2D_ARRAY_RTV { MipSlice: 0, FirstArraySlice: slice, ArraySize: 1 },
                    },
                };
                let mut view = None;
                self.d3d.CreateRenderTargetView(&tex, Some(&desc), Some(&mut view))?;
                Ok::<_, Error>(view.unwrap())
            };
            let (one, two) = if self.hdr {
                (DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_UNORM)
            } else {
                (DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM)
            };
            let (luma, chroma) = (plane(one)?, plane(two)?);
            let target = Target::Yuv { luma: &luma, chroma: &chroma, hdr: self.hdr };
            // The curve follows changes by 12 % per frame, also when the screen changes less often.
            let steps = ((time - self.converted) as f32 / STEP as f32).max(0.5);
            tonemapper.convert(&self.d3d, &self.ctx, source, target, self.size, 1.0 - 0.88f32.powf(steps))?;
            self.converted = time;
            self.submit(sample, time)
        }
    }

    /// Writes the last picture again, to cover still periods and the end of the recording.
    fn repeat(&mut self, time: i64) -> Result<()> {
        let Some(last) = self.last.clone().filter(|_| time > self.last_time) else { return Ok(()) };
        let sample = self.allocate()?;
        let ((dst, d), (src, s)) = (Self::texture(&sample)?, Self::texture(&last)?);
        unsafe { self.ctx.CopySubresourceRegion(&dst, d, 0, 0, 0, &src, s, None) };
        self.submit(sample, time)
    }

    fn submit(&mut self, sample: IMFSample, time: i64) -> Result<()> {
        unsafe {
            let buffer = sample.GetBufferByIndex(0)?;
            buffer.SetCurrentLength(buffer.cast::<IMF2DBuffer>()?.GetContiguousLength()?)?;
            sample.SetSampleTime(time)?;
            sample.SetSampleDuration(STEP)?;
            self.writer.sink.WriteSample(self.writer.video, &sample)?;
        }
        self.last = Some(sample);
        self.last_time = time;
        self.pace.advance(time);
        Ok(())
    }

    fn write_audio(&mut self, rx: &Receiver<Vec<i16>>) -> Result<()> {
        for pcm in rx.try_iter() {
            let frames = pcm.len() as i64 / 2;
            unsafe {
                let bytes = pcm.len() * 2;
                let buffer = MFCreateMemoryBuffer(bytes as u32)?;
                let mut p = std::ptr::null_mut();
                buffer.Lock(&mut p, None, None)?;
                std::ptr::copy_nonoverlapping(pcm.as_ptr().cast(), p, bytes);
                buffer.Unlock()?;
                buffer.SetCurrentLength(bytes as u32)?;
                let sample = MFCreateSample()?;
                sample.AddBuffer(&buffer)?;
                sample.SetSampleTime(self.audio_frames * SECOND / RATE)?;
                sample.SetSampleDuration(frames * SECOND / RATE)?;
                self.writer.sink.WriteSample(self.writer.audio, &sample)?;
            }
            self.audio_frames += frames;
        }
        Ok(())
    }
}

// --- audio ---------------------------------------------------------------------------------

struct Input {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    queue: Queue,
}

/// Jitter buffer between a device and the recording clock.
#[derive(Default)]
struct Queue {
    samples: VecDeque<f32>,
    /// Set while samples are played out, cleared when the device goes quiet.
    flowing: bool,
}

impl Queue {
    /// Adds the next samples to `mix`. `delay` is how far the mix trails real time.
    fn mix_into(&mut self, mix: &mut [f32], delay: usize) {
        if !self.flowing {
            // Once a full delay is buffered, its oldest sample is due right after this block.
            self.flowing = self.samples.len() >= delay;
            return;
        }
        let n = mix.len().min(self.samples.len());
        for (m, s) in mix.iter_mut().zip(self.samples.drain(..n)) {
            *m += s;
        }
        self.flowing = n == mix.len();
        // A device clock that runs fast must not add up to an audible lag.
        if self.samples.len() > delay * 5 / 2 {
            let excess = (self.samples.len() - delay) & !1;
            self.samples.drain(..excess);
        }
    }

    fn clear(&mut self) {
        self.samples.clear();
        self.flowing = false;
    }
}

impl Input {
    fn open(loopback: bool) -> Result<Input> {
        unsafe {
            let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = devices.GetDefaultAudioEndpoint(if loopback { eRender } else { eCapture }, eConsole)?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let format = WAVEFORMATEX {
                wFormatTag: 3, // IEEE float
                nChannels: 2,
                nSamplesPerSec: RATE as u32,
                nAvgBytesPerSec: RATE as u32 * 8,
                nBlockAlign: 8,
                wBitsPerSample: 32,
                cbSize: 0,
            };
            let mut flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            if loopback {
                flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
            }
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, SECOND / 5, 0, &format, None)?;
            let capture = client.GetService()?;
            client.Start()?;
            Ok(Input { client, capture, queue: Queue::default() })
        }
    }

    fn read(&mut self) -> Result<()> {
        unsafe {
            while self.capture.GetNextPacketSize()? > 0 {
                let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0, 0);
                self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                let n = frames as usize * 2;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                    self.queue.samples.extend(std::iter::repeat_n(0.0, n));
                } else {
                    self.queue.samples.extend(std::slice::from_raw_parts(data as *const f32, n));
                }
                self.capture.ReleaseBuffer(frames)?;
            }
        }
        Ok(())
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        let _ = unsafe { self.client.Stop() };
    }
}

/// Mixes system audio and microphone into a gapless track that follows the recording clock.
fn audio_thread(shared: &Shared, tx: Sender<Vec<i16>>) {
    /// How far the mix trails the clock, so device packets arrive in time.
    const DELAY: i64 = RATE / 12;
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let mut inputs: [Option<Input>; 2] = [None, None];
    let mut failed = [false; 2];
    let mut written = 0i64;
    loop {
        let stopping = shared.stop.is_set();
        for (i, wanted) in [&shared.audio, &shared.mic].into_iter().enumerate() {
            let wanted = wanted.load(Relaxed);
            if !wanted {
                inputs[i] = None;
                failed[i] = false;
            } else if inputs[i].is_none() && !failed[i] {
                match Input::open(i == 0) {
                    Ok(input) => inputs[i] = Some(input),
                    Err(e) => {
                        crate::log!("audio input {i} unavailable: {e}");
                        failed[i] = true;
                    }
                }
            }
            if let Some(input) = inputs[i].as_mut()
                && let Err(e) = input.read()
            {
                // Typically the default device changed: reopen it.
                crate::log!("audio input {i} lost: {e}");
                inputs[i] = None;
            }
        }
        let time = shared.clock.now();
        if time.is_none() || shared.clock.is_paused() {
            inputs.iter_mut().flatten().for_each(|i| i.queue.clear());
        }
        let target = time.unwrap_or(0) * RATE / SECOND - if stopping { 0 } else { DELAY };
        let frames = (target - written).max(0) as usize;
        if frames > 0 {
            let mut mix = vec![0f32; frames * 2];
            for input in inputs.iter_mut().flatten() {
                input.queue.mix_into(&mut mix, DELAY as usize * 2);
            }
            let pcm = mix.iter().map(|s| (s.clamp(-1.0, 1.0) * 32767.0) as i16).collect();
            written += frames as i64;
            if tx.send(pcm).is_err() {
                return;
            }
        }
        if stopping {
            return;
        }
        shared.stop.wait(10);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_even_and_bounded() {
        assert_eq!(output_size(1921, 1081), (1920, 1080));
        assert_eq!(output_size(3840, 2160), (3840, 2160));
        assert_eq!(output_size(5120, 1440), (4096, 1152));
        assert_eq!(output_size(1, 1), (2, 2));
    }

    #[test]
    fn frames_keep_their_rhythm() {
        assert!([59, 60, 119, 120, 240].iter().all(|r| update_interval(Some(*r)) > STEP / 2));
        assert!([75, 100, 144, 165].iter().all(|r| update_interval(Some(*r)) < STEP / 4));
        // Refresh rates with frames that come up to 0.5 ms early or late.
        for (rate, fps) in [(59.94, 59.94), (60.0, 60.0), (100.0, 60.0), (119.88, 59.94), (120.0, 60.0), (144.0, 60.0), (240.0, 60.0)] {
            let mut pace = Pace::default();
            let mut taken = Vec::new();
            for i in 0..(rate * 20.0) as i64 {
                let time = (i as f64 / rate * SECOND as f64) as i64 + [0, 3_000, -2_000, 5_000, -5_000][i as usize % 5];
                if pace.accepts(time) {
                    pace.advance(time);
                    taken.push(i);
                }
            }
            let got = taken.len() as f64 / 20.0;
            assert!((got - fps).abs() < 0.3, "{got} fps from {rate} Hz");
            let steps = taken.windows(2).map(|t| t[1] - t[0]);
            let even = (rate / fps).ceil() as i64;
            assert!(steps.clone().all(|s| s <= even), "gap of {:?} at {rate} Hz", steps.max());
        }
        // A still screen doesn't lead to a burst afterwards.
        let mut pace = Pace::default();
        pace.advance(0);
        pace.advance(5 * SECOND);
        assert!(!pace.accepts(5 * SECOND + STEP / 2));
    }

    #[test]
    fn late_audio_packets_leave_no_gap() {
        let mut q = Queue::default();
        let mut out = Vec::new();
        let mut next = 1.0;
        for tick in 0..40 {
            // Packets of 10 samples, with one arriving two ticks late.
            let packets = match tick {
                10 | 11 => 0,
                12 => 3,
                _ => 1,
            };
            for _ in 0..packets * 10 {
                q.samples.push_back(next);
                next += 1.0;
            }
            let mut mix = [0.0; 10];
            q.mix_into(&mut mix, 40);
            out.extend(mix);
        }
        let first = out.iter().position(|s| *s != 0.0).unwrap();
        assert!(out[first..].iter().enumerate().all(|(i, s)| *s == (i + 1) as f32), "{out:?}");
    }

    #[test]
    fn clock_excludes_pauses() {
        let c = Clock::default();
        assert!(c.now().is_none());
        c.begin(qpc());
        std::thread::sleep(Duration::from_millis(30));
        c.set_paused(true);
        let t = c.now().unwrap();
        std::thread::sleep(Duration::from_millis(60));
        assert_eq!(c.now().unwrap(), t);
        c.set_paused(false);
        assert!(c.now().unwrap() - t < 300_000);
    }
}
