//! BGRX pictures to H.264 on the CPU with x264. HEVC through x265 managed 13 fps at 1080p on a
//! 12-core Cortex-A720 host where x264 managed 86.

use std::ffi::{CStr, c_int};
use std::ptr;

use anyhow::{Result, bail};
use ffmpeg_sys_next as ff;

fn check(what: &str, status: c_int) -> Result<c_int> {
    if status >= 0 {
        return Ok(status);
    }

    let mut buf = [0_u8; 256];
    unsafe {
        ff::av_strerror(status, buf.as_mut_ptr().cast(), buf.len());
    }
    let why = CStr::from_bytes_until_nul(&buf).map_or_else(|_| "?".into(), CStr::to_string_lossy);
    bail!("{what}: {why}")
}

pub struct Encoder {
    context: *mut ff::AVCodecContext,
    picture: *mut ff::AVFrame,
    packet: *mut ff::AVPacket,
    scaler: *mut ff::SwsContext,
    pub size: (u32, u32),
    pts: i64,
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            ff::sws_freeContext(self.scaler);
            ff::av_packet_free(&raw mut self.packet);
            ff::av_frame_free(&raw mut self.picture);
            ff::avcodec_free_context(&raw mut self.context);
        }
    }
}

fn set(object: *mut std::ffi::c_void, key: &CStr, value: &CStr) -> Result<()> {
    check(&format!("setting {}", key.to_string_lossy()), unsafe {
        ff::av_opt_set(object, key.as_ptr(), value.as_ptr(), 0)
    })?;
    Ok(())
}

impl Encoder {
    /// 4:2:0 needs even sizes, so an odd last row or column is dropped.
    pub fn new(width: u32, height: u32) -> Result<Self> {
        let (width, height) = (width & !1, height & !1);

        if width == 0 || height == 0 {
            bail!("a {width}x{height} picture");
        }

        unsafe {
            let x264 = ff::avcodec_find_encoder_by_name(c"libx264".as_ptr());

            if x264.is_null() {
                bail!("ffmpeg has no libx264");
            }

            let mut encoder = Self {
                context: ff::avcodec_alloc_context3(x264),
                picture: ff::av_frame_alloc(),
                packet: ff::av_packet_alloc(),
                scaler: ptr::null_mut(),
                size: (width, height),
                pts: 0,
            };
            let c = &mut *encoder.context;
            c.width = width as c_int;
            c.height = height as c_int;
            c.pix_fmt = ff::AVPixelFormat::AV_PIX_FMT_YUV420P;
            c.time_base = ff::AVRational { num: 1, den: 1000 };
            c.max_b_frames = 0;
            // A lost picture is repaired by a requested keyframe, this only bounds a bad stream.
            c.gop_size = 3600;

            let private = c.priv_data;
            set(private, c"preset", c"ultrafast")?;
            set(private, c"tune", c"zerolatency")?;
            set(private, c"crf", c"20")?;
            set(private, c"forced-idr", c"1")?;
            check(
                "opening libx264",
                ff::avcodec_open2(encoder.context, x264, ptr::null_mut()),
            )?;

            let p = &mut *encoder.picture;
            p.format = ff::AVPixelFormat::AV_PIX_FMT_YUV420P as c_int;
            p.width = width as c_int;
            p.height = height as c_int;
            check(
                "av_frame_get_buffer",
                ff::av_frame_get_buffer(encoder.picture, 0),
            )?;

            encoder.scaler = ff::sws_getContext(
                width as c_int,
                height as c_int,
                ff::AVPixelFormat::AV_PIX_FMT_BGR0,
                width as c_int,
                height as c_int,
                ff::AVPixelFormat::AV_PIX_FMT_YUV420P,
                ff::SwsFlags::SWS_POINT as c_int,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null(),
            );

            if encoder.scaler.is_null() {
                bail!("no BGRX to YUV converter");
            }

            Ok(encoder)
        }
    }

    /// Encodes one BGRX picture, at least `size` large, into an Annex B access unit.
    pub fn encode(
        &mut self,
        bgrx: &[u8],
        stride: u32,
        keyframe: bool,
        millis: i64,
    ) -> Result<Option<(bool, Vec<u8>)>> {
        let (width, height) = self.size;

        if (stride as usize) < width as usize * 4 || bgrx.len() < stride as usize * height as usize
        {
            bail!("a {} byte picture for {width}x{height}", bgrx.len());
        }

        unsafe {
            check(
                "av_frame_make_writable",
                ff::av_frame_make_writable(self.picture),
            )?;
            let p = &mut *self.picture;
            ff::sws_scale(
                self.scaler,
                [bgrx.as_ptr()].as_ptr(),
                [stride as c_int].as_ptr(),
                0,
                height as c_int,
                p.data.as_ptr(),
                p.linesize.as_ptr(),
            );
            self.pts = millis.max(self.pts + 1);
            p.pts = self.pts;
            p.pict_type = if keyframe {
                ff::AVPictureType::AV_PICTURE_TYPE_I
            } else {
                ff::AVPictureType::AV_PICTURE_TYPE_NONE
            };
            check(
                "avcodec_send_frame",
                ff::avcodec_send_frame(self.context, self.picture),
            )?;

            let status = ff::avcodec_receive_packet(self.context, self.packet);

            if status == ff::AVERROR(ff::EAGAIN) {
                return Ok(None);
            }

            check("avcodec_receive_packet", status)?;
            let k = &*self.packet;
            let data = std::slice::from_raw_parts(k.data, k.size as usize).to_vec();
            let key = k.flags & ff::AV_PKT_FLAG_KEY as c_int != 0;
            ff::av_packet_unref(self.packet);
            Ok(Some((key, data)))
        }
    }
}
