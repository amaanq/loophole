//! HEVC or H.264 to dma-bufs on the GPU: VA-API decodes, then scale_vaapi converts to BGRX so the
//! picture imports like a QEMU scanout.

use std::collections::VecDeque;
use std::ffi::{CStr, c_int};
use std::os::fd::BorrowedFd;
use std::ptr;

use anyhow::{Context as _, Result, bail};
use ffmpeg_sys_next as ff;
use loophole_wire::Codec;

use crate::listener::{Frame, Plane};

// Pictures stay out of the pool until this many newer ones are shown, so the surface on
// screen is never decoded into.
const HELD: usize = 4;

fn check(what: &str, status: c_int) -> Result<c_int> {
    if status >= 0 {
        return Ok(status);
    }

    let mut text = [0_u8; 128];
    unsafe {
        ff::av_strerror(status, text.as_mut_ptr().cast(), text.len());
    }
    let text = CStr::from_bytes_until_nul(&text).map_or_else(|_| "?".into(), CStr::to_string_lossy);
    bail!("{what}: {text}")
}

struct Owned<T>(*mut T, unsafe fn(*mut *mut T));

impl<T> Drop for Owned<T> {
    fn drop(&mut self) {
        unsafe {
            (self.1)(&raw mut self.0);
        }
    }
}

unsafe fn free_frame(f: *mut *mut ff::AVFrame) {
    unsafe {
        ff::av_frame_free(f);
    }
}

unsafe fn free_codec(c: *mut *mut ff::AVCodecContext) {
    unsafe {
        ff::avcodec_free_context(c);
    }
}

unsafe fn free_graph(g: *mut *mut ff::AVFilterGraph) {
    unsafe {
        ff::avfilter_graph_free(g);
    }
}

unsafe fn free_packet(p: *mut *mut ff::AVPacket) {
    unsafe {
        ff::av_packet_free(p);
    }
}

unsafe fn free_buffer(b: *mut *mut ff::AVBufferRef) {
    unsafe {
        ff::av_buffer_unref(b);
    }
}

fn frame() -> Result<Owned<ff::AVFrame>> {
    let f = unsafe { ff::av_frame_alloc() };

    if f.is_null() {
        bail!("av_frame_alloc");
    }

    Ok(Owned(f, free_frame))
}

struct Convert {
    _graph: Owned<ff::AVFilterGraph>,
    source: *mut ff::AVFilterContext,
    sink: *mut ff::AVFilterContext,
    size: (c_int, c_int),
}

pub struct Decoder {
    codec: Owned<ff::AVCodecContext>,
    _device: Owned<ff::AVBufferRef>,
    packet: Owned<ff::AVPacket>,
    convert: Option<Convert>,
    held: VecDeque<Owned<ff::AVFrame>>,
}

// SAFETY: the decoder is used from one thread at a time.
#[expect(
    clippy::non_send_fields_in_send_ty,
    reason = "the ffmpeg contexts move with the decoder and are never shared"
)]
unsafe impl Send for Decoder {}

unsafe extern "C" fn pick_vaapi(
    _codec: *mut ff::AVCodecContext,
    mut formats: *const ff::AVPixelFormat,
) -> ff::AVPixelFormat {
    unsafe {
        while *formats != ff::AVPixelFormat::AV_PIX_FMT_NONE {
            if *formats == ff::AVPixelFormat::AV_PIX_FMT_VAAPI {
                return *formats;
            }

            formats = formats.add(1);
        }
    }

    ff::AVPixelFormat::AV_PIX_FMT_NONE
}

impl Convert {
    fn new(decoded: &ff::AVFrame) -> Result<Self> {
        unsafe {
            let graph = Owned(ff::avfilter_graph_alloc(), free_graph);

            if graph.0.is_null() {
                bail!("avfilter_graph_alloc");
            }

            let source = ff::avfilter_graph_alloc_filter(
                graph.0,
                ff::avfilter_get_by_name(c"buffer".as_ptr()),
                c"in".as_ptr(),
            );

            if source.is_null() {
                bail!("no buffer filter");
            }

            let params = ff::av_buffersrc_parameters_alloc();
            (*params).format = decoded.format;
            (*params).width = decoded.width;
            (*params).height = decoded.height;
            (*params).time_base = ff::AVRational { num: 1, den: 60 };
            (*params).hw_frames_ctx = decoded.hw_frames_ctx;
            (*params).color_space = decoded.colorspace;
            (*params).color_range = decoded.color_range;
            let status = ff::av_buffersrc_parameters_set(source, params);
            ff::av_free(params.cast());
            check("av_buffersrc_parameters_set", status)?;
            check("buffer init", ff::avfilter_init_str(source, ptr::null()))?;

            let mut scale = ptr::null_mut();
            check(
                "scale_vaapi",
                ff::avfilter_graph_create_filter(
                    &raw mut scale,
                    ff::avfilter_get_by_name(c"scale_vaapi".as_ptr()),
                    c"scale".as_ptr(),
                    c"format=bgr0:out_range=full".as_ptr(),
                    ptr::null_mut(),
                    graph.0,
                ),
            )?;

            let mut sink = ptr::null_mut();
            check(
                "buffersink",
                ff::avfilter_graph_create_filter(
                    &raw mut sink,
                    ff::avfilter_get_by_name(c"buffersink".as_ptr()),
                    c"out".as_ptr(),
                    ptr::null(),
                    ptr::null_mut(),
                    graph.0,
                ),
            )?;

            check("link", ff::avfilter_link(source, 0, scale, 0))?;
            check("link", ff::avfilter_link(scale, 0, sink, 0))?;
            check(
                "avfilter_graph_config",
                ff::avfilter_graph_config(graph.0, ptr::null_mut()),
            )?;

            Ok(Self {
                _graph: graph,
                source,
                sink,
                size: (decoded.width, decoded.height),
            })
        }
    }
}

#[expect(
    clippy::cast_ptr_alignment,
    reason = "a DRM_PRIME frame's data[0] is an AVDRMFrameDescriptor that ffmpeg allocated"
)]
fn export(converted: &ff::AVFrame) -> Result<Frame> {
    let mapped = frame()?;

    unsafe {
        (*mapped.0).format = ff::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as c_int;
        check(
            "av_hwframe_map",
            ff::av_hwframe_map(mapped.0, converted, ff::AV_HWFRAME_MAP_READ as c_int),
        )?;

        let desc = &*(*mapped.0).data[0].cast::<ff::AVDRMFrameDescriptor>();

        if desc.nb_layers != 1 {
            bail!("{} layers in a BGRX picture", desc.nb_layers);
        }

        let layer = &desc.layers[0];
        let mut planes = Vec::with_capacity(layer.nb_planes as usize);

        for p in &layer.planes[..layer.nb_planes as usize] {
            let object = &desc.objects[p.object_index as usize];
            let fd = rustix::io::fcntl_dupfd_cloexec(BorrowedFd::borrow_raw(object.fd), 0)
                .context("duplicating a picture's dma-buf")?;
            planes.push(Plane {
                fd,
                offset: p.offset as u32,
                stride: p.pitch as u32,
            });
        }

        Ok(Frame::Dmabuf {
            planes,
            width: converted.width as u32,
            height: converted.height as u32,
            fourcc: layer.format,
            modifier: desc.objects[0].format_modifier,
            y0_top: false,
        })
    }
}

impl Decoder {
    pub fn new(kind: Codec) -> Result<Self> {
        unsafe {
            let mut device = ptr::null_mut();
            check(
                "opening VA-API",
                ff::av_hwdevice_ctx_create(
                    &raw mut device,
                    ff::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                    ptr::null(),
                    ptr::null_mut(),
                    0,
                ),
            )?;
            let device = Owned(device, free_buffer);

            let id = match kind {
                Codec::Hevc => ff::AVCodecID::AV_CODEC_ID_HEVC,
                Codec::H264 => ff::AVCodecID::AV_CODEC_ID_H264,
            };
            let decoder = ff::avcodec_find_decoder(id);

            if decoder.is_null() {
                bail!("ffmpeg has no {kind:?} decoder");
            }

            let codec = Owned(ff::avcodec_alloc_context3(decoder), free_codec);
            (*codec.0).hw_device_ctx = ff::av_buffer_ref(device.0);
            (*codec.0).get_format = Some(pick_vaapi);
            (*codec.0).flags |= ff::AV_CODEC_FLAG_LOW_DELAY as c_int;
            (*codec.0).extra_hw_frames = HELD as c_int;
            check(
                "opening the decoder",
                ff::avcodec_open2(codec.0, decoder, ptr::null_mut()),
            )?;

            let packet = Owned(ff::av_packet_alloc(), free_packet);

            Ok(Self {
                codec,
                _device: device,
                packet,
                convert: None,
                held: VecDeque::with_capacity(HELD + 1),
            })
        }
    }

    /// Decodes one access unit. Without frame threading or reordering, each one gives its picture
    /// right away.
    pub fn decode(&mut self, unit: &[u8]) -> Result<Option<Frame>> {
        let decoded = frame()?;

        unsafe {
            check(
                "av_new_packet",
                ff::av_new_packet(self.packet.0, unit.len() as c_int),
            )?;
            ptr::copy_nonoverlapping(unit.as_ptr(), (*self.packet.0).data, unit.len());
            let sent = ff::avcodec_send_packet(self.codec.0, self.packet.0);
            ff::av_packet_unref(self.packet.0);
            check("avcodec_send_packet", sent)?;

            let status = ff::avcodec_receive_frame(self.codec.0, decoded.0);

            if status == ff::AVERROR(ff::EAGAIN) {
                return Ok(None);
            }

            check("avcodec_receive_frame", status)?;
            let d = &*decoded.0;

            if self
                .convert
                .as_ref()
                .is_none_or(|c| c.size != (d.width, d.height))
            {
                self.convert = None;
                self.convert = Some(Convert::new(d)?);
            }

            let convert = self.convert.as_ref().expect("set above");
            check(
                "av_buffersrc_add_frame",
                ff::av_buffersrc_add_frame_flags(convert.source, decoded.0, 0),
            )?;

            let converted = frame()?;
            check(
                "av_buffersink_get_frame",
                ff::av_buffersink_get_frame(convert.sink, converted.0),
            )?;
            let out = export(&*converted.0)?;

            self.held.push_back(converted);

            if self.held.len() > HELD {
                self.held.pop_front();
            }

            Ok(Some(out))
        }
    }
}
