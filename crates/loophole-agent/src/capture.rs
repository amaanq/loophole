use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use block2::RcBlock;
use dispatch2::DispatchQueue;
use loophole_wire::{Codec, FromAgent};
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AllocAnyThread as _, DefinedClass as _, define_class, msg_send};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_graphics::{CGDisplayCopyDisplayMode, CGDisplayMode, CGMainDisplayID};
use objc2_core_media::{
    CMSampleBuffer, CMTime, CMVideoFormatDescriptionGetHEVCParameterSetAtIndex,
    kCMSampleAttachmentKey_NotSync, kCMTimeInvalid, kCMVideoCodecType_HEVC,
};
use objc2_core_video::{
    CVImageBuffer, kCVImageBufferColorPrimaries_ITU_R_709_2,
    kCVImageBufferTransferFunction_ITU_R_709_2, kCVImageBufferYCbCrMatrix_ITU_R_709_2,
};
use objc2_foundation::{
    NSArray, NSDictionary, NSError, NSNumber, NSObject, NSObjectProtocol, NSString,
};
use objc2_screen_capture_kit::{
    SCContentFilter, SCFrameStatus, SCShareableContent, SCStream, SCStreamConfiguration,
    SCStreamFrameInfoStatus, SCStreamOutput, SCStreamOutputType,
};
use objc2_video_toolbox::{
    VTCompressionSession, VTEncodeInfoFlags, VTSessionSetProperty,
    kVTCompressionPropertyKey_AllowFrameReordering, kVTCompressionPropertyKey_AverageBitRate,
    kVTCompressionPropertyKey_ColorPrimaries, kVTCompressionPropertyKey_ExpectedFrameRate,
    kVTCompressionPropertyKey_MaxKeyFrameInterval, kVTCompressionPropertyKey_ProfileLevel,
    kVTCompressionPropertyKey_RealTime, kVTCompressionPropertyKey_TransferFunction,
    kVTCompressionPropertyKey_YCbCrMatrix, kVTEncodeFrameOptionKey_ForceKeyFrame,
    kVTProfileLevel_HEVC_Main_AutoLevel, kVTVideoEncoderSpecification_EnableLowLatencyRateControl,
    kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder,
};

/// '420v', what the HEVC encoder takes without converting.
const NV12_VIDEO_RANGE: u32 = 0x3432_3076;
const FPS: i32 = 60;
const BITRATE: i32 = 30_000_000;
// Pictures after a loss are fixed by an on-demand keyframe, this only bounds a bad stream.
const KEYFRAME_EVERY: i32 = FPS * 60;

struct Encoder {
    session: CFRetained<VTCompressionSession>,
    /// Owned by the session's callback, freed after the session is invalidated.
    tx: *mut Sender<FromAgent>,
    keyframe: AtomicBool,
    /// The last picture, encoded again for a keyframe request while the screen is still. The
    /// lock also keeps encode calls on one thread at a time.
    last: Mutex<Option<CFRetained<CVImageBuffer>>>,
    started: Instant,
}

// SAFETY: VTCompressionSession is thread-safe, and `tx` is only touched by its callback.
#[expect(clippy::non_send_fields_in_send_ty, reason = "see the SAFETY note")]
unsafe impl Send for Encoder {}
unsafe impl Sync for Encoder {}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            self.session.complete_frames(kCMTimeInvalid);
            self.session.invalidate();
            drop(Box::from_raw(self.tx));
        }
    }
}

fn set(session: &VTCompressionSession, key: &CFString, value: &CFType) -> Result<()> {
    let status = unsafe { VTSessionSetProperty(session.as_ref(), key, Some(value)) };

    if status != 0 {
        bail!("setting {key}: {status}");
    }

    Ok(())
}

fn status_of(attachments: &NSArray) -> Option<&NSDictionary> {
    attachments
        .firstObject()
        .map(|o| unsafe { &*ptr::from_ref(&*o).cast::<NSDictionary>() })
}

// The encoder hands out length-prefixed NAL units, and the decoder wants start codes.
#[expect(
    clippy::big_endian_bytes,
    reason = "HVCC NAL unit lengths are big-endian"
)]
fn annex_b(sample: &CMSampleBuffer, keyframe: bool) -> Option<Vec<u8>> {
    let block = unsafe { sample.data_buffer() }?;
    let len = unsafe { block.data_length() };
    let mut avcc = vec![0_u8; len];
    let status =
        unsafe { block.copy_data_bytes(0, len, NonNull::new(avcc.as_mut_ptr().cast::<c_void>())?) };

    if status != 0 {
        return None;
    }

    let mut out = Vec::with_capacity(len + 256);

    if keyframe {
        let desc = unsafe { sample.format_description() }?;
        let mut count = 0;
        unsafe {
            CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                &desc,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                &raw mut count,
                ptr::null_mut(),
            );
        }

        for i in 0..count {
            let (mut set, mut size) = (ptr::null(), 0);
            let status = unsafe {
                CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                    &desc,
                    i,
                    &raw mut set,
                    &raw mut size,
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            };

            if status == 0 {
                out.extend_from_slice(&[0, 0, 0, 1]);
                out.extend_from_slice(unsafe { std::slice::from_raw_parts(set, size) });
            }
        }
    }

    let mut rest = avcc.as_slice();

    while let Some((head, tail)) = rest.split_first_chunk::<4>() {
        let n = u32::from_be_bytes(*head) as usize;
        let nal = tail.get(..n)?;
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
        rest = &tail[n..];
    }

    Some(out)
}

unsafe extern "C-unwind" fn encoded(
    refcon: *mut c_void,
    _frame: *mut c_void,
    status: i32,
    _flags: VTEncodeInfoFlags,
    sample: *mut CMSampleBuffer,
) {
    let tx = unsafe { &*refcon.cast::<Sender<FromAgent>>() };
    let Some(sample) = (unsafe { sample.as_ref() }) else {
        return;
    };

    if status != 0 {
        eprintln!("loophole-agent: encoding failed: {status}");
        return;
    }

    let keyframe = unsafe { sample.sample_attachments_array(false) }.is_none_or(|a| {
        let a: &NSArray = unsafe { &*ptr::from_ref(&*a).cast() };
        status_of(a).is_none_or(|d| {
            let key: &NSString = unsafe { &*ptr::from_ref(kCMSampleAttachmentKey_NotSync).cast() };
            d.objectForKey(key).is_none()
        })
    });

    if let Some(data) = annex_b(sample, keyframe) {
        let _ = tx.send(FromAgent::Video { keyframe, data });
    }
}

impl Encoder {
    fn new(width: u32, height: u32, tx: Sender<FromAgent>) -> Result<Self> {
        let yes = CFBoolean::new(true);
        let spec = CFDictionary::<CFString, CFType>::from_slices(
            &[
                unsafe { kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder },
                unsafe { kVTVideoEncoderSpecification_EnableLowLatencyRateControl },
            ],
            &[yes.as_ref(), yes.as_ref()],
        );
        let tx = Box::into_raw(Box::new(tx));
        let mut session = ptr::null_mut();
        let status = unsafe {
            VTCompressionSession::create(
                None,
                width as i32,
                height as i32,
                kCMVideoCodecType_HEVC,
                Some(spec.as_opaque()),
                None,
                None,
                Some(encoded),
                tx.cast(),
                NonNull::from(&mut session),
            )
        };

        let Some(session) = NonNull::new(session).filter(|_| status == 0) else {
            drop(unsafe { Box::from_raw(tx) });
            bail!("creating a {width}x{height} HEVC encoder: {status}");
        };

        let encoder = Self {
            session: unsafe { CFRetained::from_raw(session) },
            tx,
            keyframe: AtomicBool::new(false),
            last: Mutex::new(None),
            started: Instant::now(),
        };
        let s = &encoder.session;
        let no = CFBoolean::new(false);

        unsafe {
            set(s, kVTCompressionPropertyKey_RealTime, yes.as_ref())?;
            set(
                s,
                kVTCompressionPropertyKey_AllowFrameReordering,
                no.as_ref(),
            )?;
            set(
                s,
                kVTCompressionPropertyKey_ProfileLevel,
                kVTProfileLevel_HEVC_Main_AutoLevel.as_ref(),
            )?;
            set(
                s,
                kVTCompressionPropertyKey_AverageBitRate,
                CFNumber::new_i32(BITRATE).as_ref(),
            )?;
            set(
                s,
                kVTCompressionPropertyKey_ExpectedFrameRate,
                CFNumber::new_i32(FPS).as_ref(),
            )?;
            set(
                s,
                kVTCompressionPropertyKey_MaxKeyFrameInterval,
                CFNumber::new_i32(KEYFRAME_EVERY).as_ref(),
            )?;
            set(
                s,
                kVTCompressionPropertyKey_ColorPrimaries,
                kCVImageBufferColorPrimaries_ITU_R_709_2.as_ref(),
            )?;
            set(
                s,
                kVTCompressionPropertyKey_TransferFunction,
                kCVImageBufferTransferFunction_ITU_R_709_2.as_ref(),
            )?;
            set(
                s,
                kVTCompressionPropertyKey_YCbCrMatrix,
                kCVImageBufferYCbCrMatrix_ITU_R_709_2.as_ref(),
            )?;
            s.prepare_to_encode_frames();
        }

        Ok(encoder)
    }

    fn encode(&self, sample: &CMSampleBuffer) {
        let complete = unsafe { sample.sample_attachments_array(false) }.is_some_and(|a| {
            let a: &NSArray = unsafe { &*ptr::from_ref(&*a).cast() };
            status_of(a).is_some_and(|d| {
                let key: &NSString = unsafe { &*ptr::from_ref(SCStreamFrameInfoStatus).cast() };
                d.objectForKey(key)
                    .and_then(|v| v.downcast::<NSNumber>().ok())
                    .is_some_and(|n| n.integerValue() == SCFrameStatus::Complete.0)
            })
        });

        let Some(image) = (unsafe { sample.image_buffer() }).filter(|_| complete) else {
            return;
        };

        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        self.submit(&image, self.keyframe.swap(false, Ordering::Relaxed));
        *last = Some(image);
    }

    fn keyframe(&self) {
        let last = self.last.lock().unwrap_or_else(PoisonError::into_inner);

        match &*last {
            Some(image) => self.submit(image, true),
            None => self.keyframe.store(true, Ordering::Relaxed),
        }
    }

    fn submit(&self, image: &CVImageBuffer, keyframe: bool) {
        let options = keyframe.then(|| {
            CFDictionary::<CFString, CFBoolean>::from_slices(
                &[unsafe { kVTEncodeFrameOptionKey_ForceKeyFrame }],
                &[CFBoolean::new(true)],
            )
        });
        let micros = self.started.elapsed().as_micros() as i64;
        let status = unsafe {
            self.session.encode_frame(
                image,
                CMTime::new(micros, 1_000_000),
                kCMTimeInvalid,
                options.as_deref().map(CFDictionary::as_opaque),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };

        if status != 0 {
            eprintln!("loophole-agent: encode_frame: {status}");
        }
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "LoopholeAgentOutput"]
    #[ivars = std::sync::Arc<Encoder>]
    struct Output;

    unsafe impl NSObjectProtocol for Output {}

    unsafe impl SCStreamOutput for Output {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            if kind == SCStreamOutputType::Screen {
                self.ivars().encode(sample);
            }
        }
    }
);

impl Output {
    fn new(encoder: std::sync::Arc<Encoder>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(encoder);
        unsafe { msg_send![super(this), init] }
    }
}

pub struct Capture {
    stream: Retained<SCStream>,
    encoder: std::sync::Arc<Encoder>,
    _output: Retained<Output>,
    size: (u32, u32),
}

// SAFETY: SCStream is used from one thread at a time, through start and stop.
#[expect(clippy::non_send_fields_in_send_ty, reason = "see the SAFETY note")]
unsafe impl Send for Capture {}

fn wait<T>(start: impl FnOnce(Sender<T>)) -> Result<T>
where
    T: 'static,
{
    let (tx, rx) = mpsc::channel();
    start(tx);
    rx.recv_timeout(Duration::from_secs(10))
        .context("ScreenCaptureKit did not answer")
}

fn error_text(error: *mut NSError) -> Option<String> {
    unsafe { error.as_ref() }.map(|e| e.localizedDescription().to_string())
}

impl Capture {
    pub fn start(tx: Sender<FromAgent>) -> Result<Self> {
        let content = wait(|done| {
            let block = RcBlock::new(
                move |content: *mut SCShareableContent, error: *mut NSError| {
                    let result = unsafe { Retained::retain(content) }
                        .ok_or_else(|| error_text(error).unwrap_or_default());
                    let _ = done.send(result);
                },
            );
            unsafe {
                SCShareableContent::getShareableContentWithCompletionHandler(&block);
            }
        })?
        .map_err(|e| anyhow::anyhow!("listing displays (is Screen Recording allowed?): {e}"))?;

        let main = CGMainDisplayID();
        let displays = unsafe { content.displays() };
        let display = displays
            .iter()
            .find(|d| unsafe { d.displayID() } == main)
            .or_else(|| displays.firstObject())
            .context("no display to capture")?;

        let mode = CGDisplayCopyDisplayMode(main);
        let width = CGDisplayMode::pixel_width(mode.as_deref()) as u32;
        let height = CGDisplayMode::pixel_height(mode.as_deref()) as u32;

        let filter = unsafe {
            SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                &display,
                &NSArray::new(),
            )
        };
        let config = unsafe { SCStreamConfiguration::new() };

        unsafe {
            config.setWidth(width as usize);
            config.setHeight(height as usize);
            config.setMinimumFrameInterval(CMTime::new(1, FPS));
            config.setPixelFormat(NV12_VIDEO_RANGE);
            config.setShowsCursor(false);
            config.setQueueDepth(4);
        }

        let encoder = std::sync::Arc::new(Encoder::new(width, height, tx.clone())?);
        let output = Output::new(std::sync::Arc::clone(&encoder));
        let stream = unsafe {
            SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                &config,
                None,
            )
        };
        let queue = DispatchQueue::new("loophole-agent.capture", None);

        unsafe {
            stream.addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*output),
                SCStreamOutputType::Screen,
                Some(&queue),
            )
        }
        .map_err(|e| anyhow::anyhow!("adding the capture output: {}", e.localizedDescription()))?;

        let _ = tx.send(FromAgent::Hello {
            width,
            height,
            codec: Codec::Hevc,
        });

        wait(|done| {
            let block = RcBlock::new(move |error: *mut NSError| {
                let _ = done.send(error_text(error));
            });
            unsafe {
                stream.startCaptureWithCompletionHandler(Some(&block));
            }
        })?
        .map_or(Ok(()), |e| {
            Err(anyhow::anyhow!("starting the capture: {e}"))
        })?;

        Ok(Self {
            stream,
            encoder,
            _output: output,
            size: (width, height),
        })
    }

    pub const fn size(&self) -> (u32, u32) {
        self.size
    }

    pub fn keyframe(&self) {
        self.encoder.keyframe();
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = wait(|done: Sender<()>| {
            let block = RcBlock::new(move |_: *mut NSError| {
                let _ = done.send(());
            });
            unsafe {
                self.stream.stopCaptureWithCompletionHandler(Some(&block));
            }
        });
    }
}
