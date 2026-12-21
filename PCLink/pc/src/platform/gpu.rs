//! Screen video on the graphics card: Desktop Duplication grabs the monitor
//! into a GPU texture, the D3D11 video processor crops, scales and converts
//! it to NV12, and the card's own H.264 encoder (a Media Foundation hardware
//! MFT) compresses it. No pixels pass through the CPU.
//!
//! Anything missing (no hardware encoder, a virtual display, a remote
//! session) fails `GpuVideo::new`, and the caller falls back to GDI + OpenH264.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use windows::core::{Interface, GUID};
use windows::Win32::Foundation::{HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};
use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_UI4};

use std::sync::{Arc, Mutex, Weak};

const RING: usize = 4;

/// One Desktop Duplication per monitor, shared by every stream of it:
/// Windows allows only one per monitor per process, and the phone and a
/// tablet may watch at once. Each stream keeps its own encoder on the same
/// device and reads the shared desktop copy.
struct Capture {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    mon: (i32, i32),
    desk: ID3D11Texture2D,
    vendor: u32,
    state: Mutex<CapState>,
}

struct CapState {
    output: IDXGIOutput1,
    dup: Option<IDXGIOutputDuplication>,
    desk_ready: bool,
    /// Bumped whenever the desktop copy changes / the pointer moves.
    picture: u64,
    pointer: u64,
}

// The device is free-threaded, its context is multithread-protected, and
// the duplication is only touched under `state`'s lock.
unsafe impl Send for Capture {}
unsafe impl Sync for Capture {}

static CAPTURES: Mutex<Vec<((i32, i32, i32, i32), Weak<Capture>)>> = Mutex::new(Vec::new());

pub struct GpuVideo<T> {
    cap: Arc<Capture>,
    /// The capture's counters as this stream last saw them.
    seen: (u64, u64),
    device: ID3D11Device,
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    mon: (i32, i32),
    desk: ID3D11Texture2D,
    desk_ready: bool,
    fps: u32,
    bitrate: u32,
    vendor: u32,
    enc: Option<Encoder<T>>,
    last_crop: Option<(i32, i32, i32, i32)>,
    /// Frames still to send after the picture last changed, so the encoder
    /// can sharpen a still image before the stream goes quiet.
    settle: u32,
    pub name: String,
}

struct Encoder<T> {
    size: (i32, i32),
    mft: IMFTransform,
    events: IMFMediaEventGenerator,
    codec: Option<ICodecAPI>,
    _manager: IMFDXGIDeviceManager,
    vp: ID3D11VideoProcessor,
    vp_enum: ID3D11VideoProcessorEnumerator,
    input_view: ID3D11VideoProcessorInputView,
    ring: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    next: usize,
    need_input: u32,
    frame_no: u64,
    pending: VecDeque<T>,
    provides_samples: bool,
    out_size: u32,
    fps: u32,
    /// Encoded frames not yet matched to their tags: (keyframe, bytes).
    done: VecDeque<(bool, Vec<u8>)>,
}

fn variant_u32(v: u32) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 { vt: VT_UI4, Anonymous: VARIANT_0_0_0 { ulVal: v }, ..Default::default() }),
        },
    }
}

/// Whether an Annex B H.264 frame holds an IDR slice and an SPS.
fn nal_kinds(d: &[u8]) -> (bool, bool) {
    let (mut idr, mut sps) = (false, false);
    let mut i = 0;
    while i + 3 < d.len() {
        if d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1 {
            match d[i + 3] & 0x1f {
                5 => idr = true,
                7 => sps = true,
                _ => {}
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    (idr, sps)
}

fn pack(a: u32, b: u32) -> u64 {
    ((a as u64) << 32) | b as u64
}

impl<T> GpuVideo<T> {
    /// Opens the monitor whose desktop rectangle is `x, y, w, h`.
    pub fn new(x: i32, y: i32, w: i32, h: i32, fps: u32, bitrate: u32) -> Result<Self> {
        let cap = Capture::get(x, y, w, h)?;
        Ok(Self {
            device: cap.device.clone(),
            vdev: cap.vdev.clone(),
            vctx: cap.vctx.clone(),
            mon: cap.mon,
            desk: cap.desk.clone(),
            desk_ready: false,
            fps,
            bitrate,
            vendor: cap.vendor,
            enc: None,
            last_crop: None,
            settle: 0,
            name: String::new(),
            // Start "behind", so the first frame always goes out.
            seen: (u64::MAX, u64::MAX),
            cap,
        })
    }
}

impl Capture {
    /// The shared capture for this monitor, opening it if no stream has.
    fn get(x: i32, y: i32, w: i32, h: i32) -> Result<Arc<Capture>> {
        let mut all = CAPTURES.lock().unwrap();
        all.retain(|(_, c)| c.strong_count() > 0);
        if let Some(c) = all.iter().find(|(r, _)| *r == (x, y, w, h)).and_then(|(_, c)| c.upgrade()) {
            return Ok(c);
        }
        let c = Arc::new(Self::open(x, y, w, h)?);
        all.push(((x, y, w, h), Arc::downgrade(&c)));
        Ok(c)
    }

    fn open(x: i32, y: i32, w: i32, h: i32) -> Result<Self> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(0x0002_0070, 0).context("starting Media Foundation")?;
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
            let mut found = None;
            let mut i = 0;
            while let Ok(adapter) = factory.EnumAdapters1(i) {
                let mut j = 0;
                while let Ok(out) = adapter.EnumOutputs(j) {
                    let d = out.GetDesc()?;
                    let r = d.DesktopCoordinates;
                    if (r.left, r.top, r.right - r.left, r.bottom - r.top) == (x, y, w, h) {
                        if d.Rotation != DXGI_MODE_ROTATION_IDENTITY && d.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED {
                            bail!("rotated monitor");
                        }
                        found = Some((adapter.clone(), out));
                    }
                    j += 1;
                }
                i += 1;
            }
            let (adapter, out) = found.ok_or_else(|| anyhow!("no DXGI output for this monitor"))?;
            let vendor = adapter.GetDesc1()?.VendorId;
            let mut device = None;
            let mut ctx = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            )
            .context("creating the D3D11 device")?;
            let device = device.ok_or_else(|| anyhow!("no device"))?;
            let ctx = ctx.ok_or_else(|| anyhow!("no context"))?;
            if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }
            let vdev: ID3D11VideoDevice = device.cast()?;
            let vctx: ID3D11VideoContext = ctx.cast()?;
            let output: IDXGIOutput1 = out.cast()?;
            let desk = texture(&device, w, h, DXGI_FORMAT_B8G8R8A8_UNORM, (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32)?;
            let dup = Some(output.DuplicateOutput(&device).context("starting Desktop Duplication")?);
            Ok(Self {
                device,
                ctx,
                vdev,
                vctx,
                mon: (w, h),
                desk,
                vendor,
                state: Mutex::new(CapState { output, dup, desk_ready: false, picture: 0, pointer: 0 }),
            })
        }
    }

    /// Copies a new desktop image in, if there is one. Returns whether the
    /// copy holds a picture, and the (picture, pointer) change counters.
    fn grab(&self) -> Result<(bool, (u64, u64))> {
        let mut st = self.state.lock().unwrap();
        if st.dup.is_none() {
            st.dup = Some(unsafe { st.output.DuplicateOutput(&self.device) }.context("starting Desktop Duplication")?);
        }
        let dup = st.dup.clone().unwrap();
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut res = None;
        match unsafe { dup.AcquireNextFrame(0, &mut info, &mut res) } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok((st.desk_ready, (st.picture, st.pointer))),
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                // Mode change, secure desktop, full-screen app: start over next time.
                st.dup = None;
                return Ok((st.desk_ready, (st.picture, st.pointer)));
            }
            Err(e) => return Err(e).context("reading the desktop"),
        }
        if info.LastPresentTime != 0 || !st.desk_ready {
            if let Some(r) = res {
                let tex: ID3D11Texture2D = r.cast()?;
                unsafe { self.ctx.CopyResource(&self.desk, &tex) };
                st.desk_ready = true;
                st.picture += 1;
            }
        }
        // The pointer isn't in the picture: the phone draws it from each
        // frame's cursor position, so a pointer move needs a (tiny) frame too.
        if info.LastMouseUpdateTime != 0 {
            st.pointer += 1;
        }
        unsafe { dup.ReleaseFrame()? };
        Ok((st.desk_ready, (st.picture, st.pointer)))
    }
}

impl<T> GpuVideo<T> {
    /// Brings the shared desktop copy up to date. True if the picture (or
    /// pointer) changed since this stream last looked.
    fn grab(&mut self) -> Result<bool> {
        let (ready, now) = self.cap.grab()?;
        self.desk_ready = ready;
        let changed = now != self.seen;
        self.seen = now;
        Ok(changed)
    }

    /// Changes the target bitrate of the running encoder (WebRTC's
    /// loss-driven rate control). Takes effect within a frame or two.
    pub fn set_bitrate(&mut self, bps: u32) {
        self.bitrate = bps;
        if let Some(c) = self.enc.as_ref().and_then(|e| e.codec.as_ref()) {
            unsafe {
                let _ = c.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &variant_u32(bps));
                let _ = c.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &variant_u32(bps.saturating_mul(2)));
            }
        }
    }

    /// Encodes the monitor area `crop` (left, top, w, h in monitor pixels)
    /// scaled to `size`, tagged `tag`. Returns the frames that came out,
    /// usually just this one, each with its tag and whether it is a keyframe.
    pub fn frame(&mut self, crop: (i32, i32, i32, i32), size: (i32, i32), force_key: bool, tag: T) -> Result<Vec<(T, Vec<u8>, bool)>> {
        let changed = self.grab()?;
        if !self.desk_ready {
            return Ok(Vec::new());
        }
        if self.enc.as_ref().map(|e| e.size) != Some(size) {
            self.enc = None;
            let enc = Encoder::new(self, size)?;
            self.enc = Some(enc);
            self.last_crop = None;
        }
        let moved = self.last_crop != Some(crop);
        // A pan or zoom is just motion to the encoder: no keyframe, so the
        // picture stays sharp instead of restarting soft after every move.
        let key = force_key;
        if changed || key || moved {
            self.settle = self.fps; // about a second of refinement
        } else if self.settle == 0 {
            // Nothing new: just collect anything the encoder still owes.
            return self.enc.as_mut().unwrap().drain(Duration::ZERO);
        } else {
            self.settle -= 1;
        }
        self.last_crop = Some(crop);
        let (mw, mh) = self.mon;
        let src = RECT {
            left: crop.0.clamp(0, mw - 1),
            top: crop.1.clamp(0, mh - 1),
            right: (crop.0 + crop.2).clamp(1, mw),
            bottom: (crop.1 + crop.3).clamp(1, mh),
        };
        let enc = self.enc.as_mut().unwrap();
        enc.submit(&self.vctx, src, key, tag)?;
        enc.drain(Duration::from_millis(100))
    }
}

fn texture(device: &ID3D11Device, w: i32, h: i32, format: DXGI_FORMAT, bind: u32) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w as u32,
        Height: h as u32,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut t = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut t))? };
    t.ok_or_else(|| anyhow!("no texture"))
}

impl<T> Encoder<T> {
    fn new(g: &mut GpuVideo<T>, size: (i32, i32)) -> Result<Self> {
        let (w, h) = size;
        unsafe {
            // Video processor: whole monitor in, `size` NV12 out.
            let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL { Numerator: g.fps, Denominator: 1 },
                InputWidth: g.mon.0 as u32,
                InputHeight: g.mon.1 as u32,
                OutputFrameRate: DXGI_RATIONAL { Numerator: g.fps, Denominator: 1 },
                OutputWidth: w as u32,
                OutputHeight: h as u32,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            };
            let vp_enum = g.vdev.CreateVideoProcessorEnumerator(&content).context("video processor")?;
            let vp = g.vdev.CreateVideoProcessor(&vp_enum, 0)?;
            let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 } },
            };
            let mut input_view = None;
            g.vdev.CreateVideoProcessorInputView(&g.desk, &vp_enum, &in_desc, Some(&mut input_view))?;
            let input_view = input_view.ok_or_else(|| anyhow!("no input view"))?;
            let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
            };
            let mut ring = Vec::new();
            for _ in 0..RING {
                let t = texture(&g.device, w, h, DXGI_FORMAT_NV12, (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0) as u32)
                    .or_else(|_| texture(&g.device, w, h, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET.0 as u32))?;
                let mut v = None;
                g.vdev.CreateVideoProcessorOutputView(&t, &vp_enum, &out_desc, Some(&mut v))?;
                ring.push((t, v.ok_or_else(|| anyhow!("no output view"))?));
            }
            // RGB full range in; BT.601 limited range out, as OpenH264 made it.
            g.vctx.VideoProcessorSetStreamColorSpace(&vp, 0, &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 });
            g.vctx.VideoProcessorSetOutputColorSpace(&vp, &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 1 << 4 });
            g.vctx.VideoProcessorSetStreamFrameFormat(&vp, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            g.vctx.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
            let full = RECT { left: 0, top: 0, right: w, bottom: h };
            g.vctx.VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&full));
            g.vctx.VideoProcessorSetOutputTargetRect(&vp, true, Some(&full));

            // The card's H.264 encoder.
            let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
            let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
            let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&input),
                Some(&output),
                &mut list,
                &mut count,
            )?;
            let acts: Vec<IMFActivate> = (0..count as usize).filter_map(|i| (*list.add(i)).take()).collect();
            if !list.is_null() {
                CoTaskMemFree(Some(list as *const _));
            }
            if acts.is_empty() {
                bail!("no hardware H.264 encoder");
            }
            let ven = format!("VEN_{:04X}", g.vendor);
            let vendor_of = |a: &IMFActivate| -> String {
                let mut p = windows::core::PWSTR::null();
                let mut n = 0u32;
                if a.GetAllocatedString(&MFT_ENUM_HARDWARE_VENDOR_ID_Attribute, &mut p, &mut n).is_ok() {
                    let s = p.to_string().unwrap_or_default();
                    CoTaskMemFree(Some(p.0 as *const _));
                    s
                } else {
                    String::new()
                }
            };
            let mut order: Vec<&IMFActivate> = acts.iter().filter(|a| vendor_of(a).eq_ignore_ascii_case(&ven)).collect();
            order.extend(acts.iter().filter(|a| !vendor_of(a).eq_ignore_ascii_case(&ven)));

            let mut token = 0u32;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.ok_or_else(|| anyhow!("no device manager"))?;
            manager.ResetDevice(&g.device, token)?;

            let mut last_err = anyhow!("no encoder accepted the device");
            for act in order {
                match Self::open(act, &manager, g, size) {
                    Ok((mft, codec, name)) => {
                        let events: IMFMediaEventGenerator = mft.cast()?;
                        let info = mft.GetOutputStreamInfo(0)?;
                        g.name = if name.is_empty() { format!("vendor {:04x} hardware H.264", g.vendor) } else { name };
                        return Ok(Self {
                            size,
                            mft,
                            events,
                            codec,
                            _manager: manager,
                            vp,
                            vp_enum,
                            input_view,
                            ring,
                            next: 0,
                            need_input: 0,
                            frame_no: 0,
                            pending: VecDeque::new(),
                            provides_samples: info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0,
                            out_size: info.cbSize.max(1 << 20),
                            fps: g.fps,
                            done: VecDeque::new(),
                        });
                    }
                    Err(e) => last_err = e,
                }
            }
            Err(last_err)
        }
    }

    unsafe fn open(act: &IMFActivate, manager: &IMFDXGIDeviceManager, g: &GpuVideo<T>, (w, h): (i32, i32)) -> Result<(IMFTransform, Option<ICodecAPI>, String)> {
        let mut p = windows::core::PWSTR::null();
        let mut n = 0u32;
        let name = if act.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut p, &mut n).is_ok() {
            let s = p.to_string().unwrap_or_default();
            CoTaskMemFree(Some(p.0 as *const _));
            s
        } else {
            "hardware encoder".into()
        };
        let mft: IMFTransform = act.ActivateObject()?;
        if let Ok(attrs) = mft.GetAttributes() {
            let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
        }
        mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize).context("giving the encoder the device")?;

        let codec = mft.cast::<ICodecAPI>().ok();
        if let Some(c) = &codec {
            let set = |what: &str, api: &GUID, v: u32| -> bool {
                let ok = c.IsSupported(api).is_ok() && c.SetValue(api, &variant_u32(v)).is_ok();
                tracing::debug!("encoder {what} = {v}: {}", if ok { "ok" } else { "refused" });
                ok
            };
            set("low latency", &CODECAPI_AVLowLatencyMode, 1);
            // Variable rate, so a still screen costs next to nothing (CBR pads
            // every frame up to the full rate). First mode the card takes.
            let _ = set("rate mode", &CODECAPI_AVEncCommonRateControlMode, 1) // peak-constrained VBR
                || set("rate mode", &CODECAPI_AVEncCommonRateControlMode, 4) // low-delay VBR
                || set("rate mode", &CODECAPI_AVEncCommonRateControlMode, 2); // unconstrained VBR
            set("mean bitrate", &CODECAPI_AVEncCommonMeanBitRate, g.bitrate);
            set("max bitrate", &CODECAPI_AVEncCommonMaxBitRate, g.bitrate * 2);
            set("gop", &CODECAPI_AVEncMPVGOPSize, g.fps * 4);
            set("b frames", &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
            // One reference frame: least delay, and any phone decoder copes.
            set("ref frames", &CODECAPI_AVEncVideoMaxNumRefFrame, 1);
            set("ltr", &CODECAPI_AVEncVideoLTRBufferControl, 0);
            set("speed", &CODECAPI_AVEncCommonQualityVsSpeed, 50);
        }

        let out = MFCreateMediaType()?;
        out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        out.SetUINT32(&MF_MT_AVG_BITRATE, g.bitrate)?;
        out.SetUINT64(&MF_MT_FRAME_SIZE, pack(w as u32, h as u32))?;
        out.SetUINT64(&MF_MT_FRAME_RATE, pack(g.fps, 1))?;
        out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32)?;
        // Level 5.1: room for 2560x1440 (and 4K) at 30 fps; 4.x tops out near 1080p.
        let _ = out.SetUINT32(&MF_MT_MPEG2_LEVEL, 51);
        mft.SetOutputType(0, &out, 0).context("encoder output type")?;

        let inp = MFCreateMediaType()?;
        inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        inp.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        inp.SetUINT64(&MF_MT_FRAME_SIZE, pack(w as u32, h as u32))?;
        inp.SetUINT64(&MF_MT_FRAME_RATE, pack(g.fps, 1))?;
        inp.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        mft.SetInputType(0, &inp, 0).context("encoder input type")?;

        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        Ok((mft, codec, name))
    }

    /// Converts the desktop into the next NV12 texture and hands it over.
    fn submit(&mut self, vctx: &ID3D11VideoContext, src: RECT, key: bool, tag: T) -> Result<()> {
        unsafe {
            // Wait for the encoder to ask for input (it asks right after each output).
            let deadline = Instant::now() + Duration::from_millis(200);
            while self.need_input == 0 {
                if !self.poll()? {
                    if Instant::now() > deadline {
                        bail!("hardware encoder stopped asking for frames");
                    }
                    std::thread::sleep(Duration::from_micros(500));
                }
            }
            let (tex, view) = &self.ring[self.next];
            self.next = (self.next + 1) % RING;
            vctx.VideoProcessorSetStreamSourceRect(&self.vp, 0, true, Some(&src));
            let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(self.input_view.clone())),
                ..Default::default()
            };
            let r = vctx.VideoProcessorBlt(&self.vp, view, 0, &[stream.clone()]);
            drop(ManuallyDrop::into_inner(stream.pInputSurface));
            r.context("scaling the frame")?;

            if key {
                if let Some(c) = &self.codec {
                    let _ = c.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &variant_u32(1));
                }
            }
            let buf = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, tex, 0, false)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buf)?;
            let step = 10_000_000i64 / self.fps.max(1) as i64;
            sample.SetSampleTime(self.frame_no as i64 * step)?;
            sample.SetSampleDuration(step)?;
            self.frame_no += 1;
            self.mft.ProcessInput(0, &sample, 0).context("encoding the frame")?;
            self.need_input -= 1;
            self.pending.push_back(tag);
            Ok(())
        }
    }

    /// Waits up to `wait` for every submitted frame to come out, and returns
    /// those that did, matched to their tags in order.
    fn drain(&mut self, wait: Duration) -> Result<Vec<(T, Vec<u8>, bool)>> {
        let deadline = Instant::now() + wait;
        loop {
            while self.poll()? {}
            if self.done.len() >= self.pending.len() || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_micros(300));
        }
        let mut out = Vec::new();
        while let (Some(_), Some(_)) = (self.done.front(), self.pending.front()) {
            let (key, data) = self.done.pop_front().unwrap();
            out.push((self.pending.pop_front().unwrap(), data, key));
        }
        Ok(out)
    }

    /// Handles one queued encoder event. False if there was none.
    fn poll(&mut self) -> Result<bool> {
        let ev = match unsafe { self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
            Ok(ev) => ev,
            Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        let kind = unsafe { ev.GetType()? };
        if kind == METransformNeedInput.0 as u32 {
            self.need_input += 1;
        } else if kind == METransformHaveOutput.0 as u32 {
            self.output()?;
        }
        Ok(true)
    }

    fn output(&mut self) -> Result<()> {
        unsafe {
            loop {
                let sample = if self.provides_samples {
                    None
                } else {
                    let s = MFCreateSample()?;
                    s.AddBuffer(&MFCreateMemoryBuffer(self.out_size)?)?;
                    Some(s)
                };
                let mut out = [MFT_OUTPUT_DATA_BUFFER { dwStreamID: 0, pSample: ManuallyDrop::new(sample), dwStatus: 0, pEvents: ManuallyDrop::new(None) }];
                let mut status = 0u32;
                let r = self.mft.ProcessOutput(0, &mut out, &mut status);
                let sample = ManuallyDrop::into_inner(std::mem::replace(&mut out[0].pSample, ManuallyDrop::new(None)));
                drop(ManuallyDrop::into_inner(std::mem::replace(&mut out[0].pEvents, ManuallyDrop::new(None))));
                match r {
                    Ok(()) => {}
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        let t = self.mft.GetOutputAvailableType(0, 0)?;
                        self.mft.SetOutputType(0, &t, 0)?;
                        continue;
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                    Err(e) => return Err(e).context("reading the encoded frame"),
                }
                let Some(sample) = sample else { return Ok(()) };
                let buf = sample.ConvertToContiguousBuffer()?;
                let mut ptr = std::ptr::null_mut();
                let mut len = 0u32;
                buf.Lock(&mut ptr, None, Some(&mut len))?;
                let mut data = std::slice::from_raw_parts(ptr, len as usize).to_vec();
                buf.Unlock()?;
                let (idr, sps) = nal_kinds(&data);
                if idr && !sps {
                    if let Ok(t) = self.mft.GetOutputCurrentType(0) {
                        let mut p = std::ptr::null_mut();
                        let mut n = 0u32;
                        if t.GetAllocatedBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut p, &mut n).is_ok() {
                            let head = std::slice::from_raw_parts(p, n as usize).to_vec();
                            CoTaskMemFree(Some(p as *const _));
                            data.splice(0..0, head);
                        }
                    }
                }
                self.done.push_back((idr, data));
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Real hardware: `cargo test --release gpu_live -- --ignored --nocapture`.
    #[test]
    #[ignore]
    /// Two devices watching at once: two captures + encoders in one process.
    fn gpu_two_streams() {
        let m = crate::platform::monitors().into_iter().next().unwrap();
        let run = move || {
            let mut g = GpuVideo::<u32>::new(m.x, m.y, m.width, m.height, 30, 8_000_000).unwrap();
            let mut n = 0;
            let t = Instant::now();
            for i in 0..60u32 {
                n += g.frame((0, 0, m.width, m.height), (1280, 720), i == 0, i).unwrap().len();
                std::thread::sleep(Duration::from_millis(33));
            }
            (n, t.elapsed())
        };
        let a = std::thread::spawn(run);
        let b = std::thread::spawn(run);
        let (ra, rb) = (a.join().unwrap(), b.join().unwrap());
        println!("stream a: {ra:?}, stream b: {rb:?}");
        assert!(ra.0 >= 50 && rb.0 >= 50, "both streams deliver frames");
    }

    #[test]
    #[ignore]
    fn gpu_live() {
        let m = crate::platform::monitors().into_iter().next().unwrap();
        let _ = tracing_subscriber::fmt().with_max_level(tracing::Level::DEBUG).try_init();
        let mut g = GpuVideo::<u32>::new(m.x, m.y, m.width, m.height, 30, 12_000_000).unwrap();
        println!("encoder: {}", g.name);
        let mut dec = openh264::decoder::Decoder::new().unwrap();
        let (mut frames, mut bytes, mut keys, mut decoded) = (0, 0, 0, 0);
        let t = Instant::now();
        let mut worst = Duration::ZERO;
        let mut dump = Vec::new();
        for i in 0..90u32 {
            // Pan around half-way through, like a zoomed phone would.
            let crop = if i < 45 { (0, 0, m.width, m.height) } else { ((i as i32 - 45) * 8, 100, m.width / 2, m.height / 2) };
            let t0 = Instant::now();
            for (_, data, key) in g.frame(crop, (m.width & !1, m.height & !1), i == 0 || i % 30 == 29, i).unwrap() {
                frames += 1;
                bytes += data.len();
                dump.extend_from_slice(&data);
                keys += key as u32;
                let r = dec.decode(&data);
                let ok = matches!(r, Ok(Some(_)));
                if ok {
                    decoded += 1;
                } else {
                    let nals: Vec<u8> = data.windows(4).filter(|w| w[0] == 0 && w[1] == 0 && w[2] == 1).map(|w| w[3] & 0x1f).collect();
                    println!("frame {i}: key {key}, {} bytes, nals {nals:?}, {:?}", data.len(), r.err());
                }
            }
            if t0.elapsed() > Duration::from_millis(40) { println!("frame {i}: {} ms", t0.elapsed().as_millis()); }
            worst = worst.max(t0.elapsed());
            std::thread::sleep(Duration::from_millis(33).saturating_sub(t0.elapsed()));
        }
        println!("{frames} frames, {keys} keyframes, {decoded} decoded, {} KB, worst {} ms, {:.1} s", bytes / 1024, worst.as_millis(), t.elapsed().as_secs_f64());
        if let Ok(p) = std::env::var("GPU_DUMP") {
            std::fs::write(p, &dump).unwrap();
        }
        assert!(frames > 30);
    }
}
