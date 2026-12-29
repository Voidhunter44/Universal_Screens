//! Hardware path for mirroring: DXGI Desktop Duplication -> D3D11 video
//! processor (BGRA to NV12, plus scaling) -> Media Foundation H.264 encoder.
//! Frames stay on the GPU the whole way. [`crate::stream`] falls back to
//! openh264 if any of it can't be set up.

use std::mem::ManuallyDrop;
use std::sync::Once;

use windows::core::{Interface, Result, GUID};
use windows::Win32::Foundation::{E_FAIL, HMODULE};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D10::ID3D10Multithread;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::WindowsAndMessaging::{GetCursorInfo, CURSORINFO};

/// NV12 textures to rotate through, the encoder can still be reading the last one.
const POOL: usize = 4;

struct Capture {
    dup: Option<IDXGIOutputDuplication>,
    output: IDXGIOutput1,
    /// Last desktop image, without the pointer.
    desktop: ID3D11Texture2D,
    /// `desktop` plus the pointer. This is what gets converted.
    composed: ID3D11Texture2D,
    left: i32,
    top: i32,
    cursor: (i32, i32, isize, u32),
}

struct Convert {
    ctx: ID3D11VideoContext,
    processor: ID3D11VideoProcessor,
    input: ID3D11VideoProcessorInputView,
    outputs: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    next: usize,
}

struct Encoder {
    mft: IMFTransform,
    /// Set for hardware encoders, which are asynchronous.
    events: Option<IMFMediaEventGenerator>,
    wants_input: u32,
    provides_samples: bool,
    out_size: u32,
    _manager: IMFDXGIDeviceManager,
}

pub(crate) struct Pipeline {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    capture: Capture,
    convert: Convert,
    encoder: Encoder,
    fps: u32,
    frames: i64,
}

impl Pipeline {
    /// `left`/`top` pick the monitor, `src` is its size and `out` the encode size.
    pub(crate) fn new(
        left: i32,
        top: i32,
        src: (u32, u32),
        out: (u32, u32),
        fps: u32,
        bitrate: u32,
    ) -> Result<Self> {
        unsafe {
            // S_FALSE if this thread already did it, which is fine
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            static STARTED: Once = Once::new();
            STARTED.call_once(|| {
                let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
            });

            let (adapter, output) = find_output(left, top)?;
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let device: ID3D11Device = device.ok_or(E_FAIL)?;
            let context: ID3D11DeviceContext = context.ok_or(E_FAIL)?;
            // the encoder touches the device from its own threads
            let _ = device
                .cast::<ID3D10Multithread>()?
                .SetMultithreadProtected(true);

            let dup = output.DuplicateOutput(&device)?;
            let desc = dup.GetDesc();
            if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY
                && desc.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED
            {
                // the duplicated image comes out unrotated, leave that to GDI
                return Err(E_FAIL.into());
            }
            let (w, h) = (desc.ModeDesc.Width, desc.ModeDesc.Height);
            if w & !1 != src.0 || h & !1 != src.1 {
                return Err(E_FAIL.into());
            }

            let desktop = texture(&device, w, h, DXGI_FORMAT_B8G8R8A8_UNORM, 0)?;
            let composed = texture(
                &device,
                w,
                h,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                D3D11_RESOURCE_MISC_GDI_COMPATIBLE.0 as u32,
            )?;
            let convert = Convert::new(&device, &context, &composed, (w, h), out, fps)?;
            let encoder = Encoder::new(&device, out, fps, bitrate)?;

            Ok(Self {
                device,
                context,
                capture: Capture {
                    dup: Some(dup),
                    output,
                    desktop,
                    composed,
                    left,
                    top,
                    cursor: (0, 0, 0, 0),
                },
                convert,
                encoder,
                fps,
                frames: 0,
            })
        }
    }

    /// Grab and encode. `None` when nothing on screen changed and `force` is off.
    /// The result is Annex-B, and may be empty while the encoder warms up.
    pub(crate) fn next_frame(&mut self, force: bool) -> Result<Option<Vec<u8>>> {
        unsafe {
            let new_image = self.capture.update(&self.device, &self.context)?;
            let cursor = cursor_state();
            let moved = cursor != self.capture.cursor;
            if !new_image && !moved && !force {
                return Ok(None);
            }
            self.capture.cursor = cursor;
            self.compose()?;
            let nv12 = self.convert.run()?;

            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &nv12, 0, false)?;
            let len = buffer.cast::<IMF2DBuffer>()?.GetContiguousLength()?;
            buffer.SetCurrentLength(len)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            let duration = 10_000_000 / i64::from(self.fps);
            sample.SetSampleTime(self.frames * duration)?;
            sample.SetSampleDuration(duration)?;
            self.frames += 1;

            self.encoder.encode(&sample).map(Some)
        }
    }

    /// SPS/PPS from the output type, for encoders that don't repeat them in band.
    pub(crate) fn sequence_header(&self) -> Option<Vec<u8>> {
        unsafe {
            let kind = self.encoder.mft.GetOutputCurrentType(0).ok()?;
            let size = kind.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER).ok()?;
            let mut blob = vec![0u8; size as usize];
            kind.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, None)
                .ok()?;
            Some(blob)
        }
    }

    unsafe fn compose(&self) -> Result<()> {
        self.context
            .CopyResource(&self.capture.composed, &self.capture.desktop);
        let surface: IDXGISurface1 = self.capture.composed.cast()?;
        let hdc = surface.GetDC(false)?;
        crate::snapshot::draw_cursor(hdc, self.capture.left, self.capture.top);
        surface.ReleaseDC(None)
    }
}

impl Capture {
    /// Pull the newest desktop image if there is one.
    unsafe fn update(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
    ) -> Result<bool> {
        if self.dup.is_none() {
            // Fails for as long as the lock screen or a UAC prompt is up.
            self.dup = self.output.DuplicateOutput(device).ok();
            // a mode change needs a new StreamStart, so give up on this session
            if let Some(dup) = &self.dup {
                let mode = dup.GetDesc().ModeDesc;
                let mut ours = D3D11_TEXTURE2D_DESC::default();
                self.desktop.GetDesc(&mut ours);
                if (mode.Width, mode.Height) != (ours.Width, ours.Height) {
                    return Err(windows::core::Error::new(E_FAIL, "the screen changed size"));
                }
            }
        }
        let Some(dup) = &self.dup else {
            return Ok(false);
        };

        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        match dup.AcquireNextFrame(0, &mut info, &mut resource) {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(false),
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                self.dup = None;
                return Ok(false);
            }
            Err(e) => return Err(e),
        }
        // LastPresentTime is 0 when only the pointer moved
        let changed = info.LastPresentTime != 0;
        let copied = match resource {
            Some(r) if changed => r.cast::<ID3D11Texture2D>().map(|t| {
                context.CopyResource(&self.desktop, &t);
            }),
            _ => Ok(()),
        };
        dup.ReleaseFrame()?;
        copied?;
        Ok(changed)
    }
}

impl Convert {
    unsafe fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        source: &ID3D11Texture2D,
        src: (u32, u32),
        out: (u32, u32),
        fps: u32,
    ) -> Result<Self> {
        let video: ID3D11VideoDevice = device.cast()?;
        let ctx: ID3D11VideoContext = context.cast()?;
        let rate = DXGI_RATIONAL {
            Numerator: fps,
            Denominator: 1,
        };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: src.0,
            InputHeight: src.1,
            OutputFrameRate: rate,
            OutputWidth: out.0,
            OutputHeight: out.1,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let types = video.CreateVideoProcessorEnumerator(&content)?;
        let processor = video.CreateVideoProcessor(&types, 0)?;

        let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        let mut input = None;
        video.CreateVideoProcessorInputView(source, &types, &in_desc, Some(&mut input))?;

        let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        let mut outputs = Vec::with_capacity(POOL);
        for _ in 0..POOL {
            let tex = texture(device, out.0, out.1, DXGI_FORMAT_NV12, 0)?;
            let mut view = None;
            video.CreateVideoProcessorOutputView(&tex, &types, &out_desc, Some(&mut view))?;
            outputs.push((tex, view.ok_or(E_FAIL)?));
        }

        Ok(Self {
            ctx,
            processor,
            input: input.ok_or(E_FAIL)?,
            outputs,
            next: 0,
        })
    }

    unsafe fn run(&mut self) -> Result<ID3D11Texture2D> {
        let (tex, view) = &self.outputs[self.next];
        self.next = (self.next + 1) % self.outputs.len();
        let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(Some(self.input.clone())),
            ..Default::default()
        }];
        let result = self
            .ctx
            .VideoProcessorBlt(&self.processor, view, 0, &streams);
        ManuallyDrop::drop(&mut streams[0].pInputSurface);
        result?;
        Ok(tex.clone())
    }
}

impl Encoder {
    /// First encoder that accepts our device and formats. On laptops with two
    /// GPUs the first one listed often belongs to the other adapter.
    unsafe fn new(device: &ID3D11Device, size: (u32, u32), fps: u32, bitrate: u32) -> Result<Self> {
        // the software one is only for testing on machines without a GPU
        let kind = if std::env::var_os("SCREENS_MF_SOFTWARE").is_some() {
            MFT_ENUM_FLAG_SYNCMFT
        } else {
            MFT_ENUM_FLAG_HARDWARE
        };
        let wanted = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };
        let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0;
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            kind | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&wanted),
            &mut list,
            &mut count,
        )?;
        let mut found = Vec::new();
        for i in 0..count as usize {
            if let Some(a) = std::ptr::read(list.add(i)) {
                found.push(a);
            }
        }
        CoTaskMemFree(Some(list.cast()));

        let mut last = windows::core::Error::from(E_FAIL);
        for activate in found {
            match Self::open(&activate, device, size, fps, bitrate) {
                Ok(encoder) => return Ok(encoder),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    unsafe fn open(
        activate: &IMFActivate,
        device: &ID3D11Device,
        size: (u32, u32),
        fps: u32,
        bitrate: u32,
    ) -> Result<Self> {
        let mft: IMFTransform = activate.ActivateObject()?;
        let attributes = mft.GetAttributes().ok();
        let asynchronous = attributes
            .as_ref()
            .is_some_and(|a| a.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0);

        let mut token = 0;
        let mut manager = None;
        MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
        let manager: IMFDXGIDeviceManager = manager.ok_or(E_FAIL)?;
        manager.ResetDevice(device, token)?;

        if asynchronous {
            let a = attributes.as_ref().ok_or(E_FAIL)?;
            a.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;
        }

        if let Ok(codec) = mft.cast::<ICodecAPI>() {
            // not every vendor takes all of these
            let set = |key: &GUID, value: VARIANT| {
                let _ = codec.SetValue(key, &value);
            };
            set(&CODECAPI_AVLowLatencyMode, VARIANT::from(true));
            set(
                &CODECAPI_AVEncCommonRateControlMode,
                VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32),
            );
            set(&CODECAPI_AVEncCommonMeanBitRate, VARIANT::from(bitrate));
            set(&CODECAPI_AVEncMPVGOPSize, VARIANT::from(fps * 2));
            set(&CODECAPI_AVEncMPVDefaultBPictureCount, VARIANT::from(0u32));
        }

        // output type has to be set before the input type
        let out = video_type(&MFVideoFormat_H264, size, fps)?;
        out.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
        out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Base.0 as u32)?;
        mft.SetOutputType(0, &out, 0)?;
        mft.SetInputType(0, &video_type(&MFVideoFormat_NV12, size, fps)?, 0)?;

        let info = mft.GetOutputStreamInfo(0)?;
        let provides =
            MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0;

        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

        Ok(Self {
            events: if asynchronous {
                Some(mft.cast()?)
            } else {
                None
            },
            mft,
            wants_input: 0,
            provides_samples: info.dwFlags & provides as u32 != 0,
            out_size: info.cbSize.max(size.0 * size.1),
            _manager: manager,
        })
    }

    unsafe fn encode(&mut self, sample: &IMFSample) -> Result<Vec<u8>> {
        let mut data = Vec::new();
        let Some(events) = self.events.clone() else {
            self.mft.ProcessInput(0, sample, 0)?;
            while self.drain(&mut data)? {}
            return Ok(data);
        };

        while self.wants_input == 0 {
            self.handle(&events, &mut data)?;
        }
        self.mft.ProcessInput(0, sample, 0)?;
        self.wants_input -= 1;
        // either the encoded frame or a request for more, whichever comes first
        self.handle(&events, &mut data)?;
        Ok(data)
    }

    unsafe fn handle(&mut self, events: &IMFMediaEventGenerator, data: &mut Vec<u8>) -> Result<()> {
        let kind = events
            .GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))?
            .GetType()?;
        if kind == METransformNeedInput.0 as u32 {
            self.wants_input += 1;
        } else if kind == METransformHaveOutput.0 as u32 {
            self.drain(data)?;
        }
        Ok(())
    }

    /// One `ProcessOutput`. False once the encoder has nothing left.
    unsafe fn drain(&mut self, data: &mut Vec<u8>) -> Result<bool> {
        let ours = if self.provides_samples {
            None
        } else {
            let sample = MFCreateSample()?;
            sample.AddBuffer(&MFCreateMemoryBuffer(self.out_size)?)?;
            Some(sample)
        };
        let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(ours),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status = 0;
        let result = self.mft.ProcessOutput(0, &mut buffers, &mut status);
        let sample = ManuallyDrop::take(&mut buffers[0].pSample);
        ManuallyDrop::drop(&mut buffers[0].pEvents);
        match result {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(false),
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                let kind = self.mft.GetOutputAvailableType(0, 0)?;
                self.mft.SetOutputType(0, &kind, 0)?;
                return Ok(true);
            }
            Err(e) => return Err(e),
        }
        let buffer = sample.ok_or(E_FAIL)?.ConvertToContiguousBuffer()?;
        let mut start = std::ptr::null_mut();
        let mut len = 0;
        buffer.Lock(&mut start, None, Some(&mut len))?;
        data.extend_from_slice(std::slice::from_raw_parts(start, len as usize));
        buffer.Unlock()?;
        Ok(true)
    }
}

unsafe fn video_type(subtype: &GUID, size: (u32, u32), fps: u32) -> Result<IMFMediaType> {
    let kind = MFCreateMediaType()?;
    kind.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    kind.SetGUID(&MF_MT_SUBTYPE, subtype)?;
    kind.SetUINT64(
        &MF_MT_FRAME_SIZE,
        u64::from(size.0) << 32 | u64::from(size.1),
    )?;
    kind.SetUINT64(&MF_MT_FRAME_RATE, u64::from(fps) << 32 | 1)?;
    kind.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    Ok(kind)
}

unsafe fn texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    misc: u32,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: misc,
    };
    let mut out = None;
    device.CreateTexture2D(&desc, None, Some(&mut out))?;
    out.ok_or_else(|| E_FAIL.into())
}

/// The adapter and output whose desktop rectangle starts at `left`/`top`.
unsafe fn find_output(left: i32, top: i32) -> Result<(IDXGIAdapter1, IDXGIOutput1)> {
    let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
    let mut a = 0;
    while let Ok(adapter) = factory.EnumAdapters1(a) {
        let mut o = 0;
        while let Ok(output) = adapter.EnumOutputs(o) {
            let at = output.GetDesc()?.DesktopCoordinates;
            if at.left == left && at.top == top {
                return Ok((adapter, output.cast()?));
            }
            o += 1;
        }
        a += 1;
    }
    Err(E_FAIL.into())
}

/// Position, shape and visibility of the pointer, to tell when it needs redrawing.
unsafe fn cursor_state() -> (i32, i32, isize, u32) {
    let mut ci = CURSORINFO {
        cbSize: std::mem::size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    if GetCursorInfo(&mut ci).is_err() {
        return (0, 0, 0, 0);
    }
    (
        ci.ptScreenPos.x,
        ci.ptScreenPos.y,
        ci.hCursor.0 as isize,
        ci.flags.0,
    )
}
