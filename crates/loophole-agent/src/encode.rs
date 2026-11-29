//! BGRX pictures to H.264 on the CPU with x264. HEVC through x265 managed 13 fps at 1080p on a
//! 12-core Cortex-A720 host where x264 managed 86.

use std::ffi::{CStr, c_int};
use std::{ptr, thread};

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
    pub size: (u32, u32),
    pts: i64,
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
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

            let encoder = Self {
                context: ff::avcodec_alloc_context3(x264),
                picture: ff::av_frame_alloc(),
                packet: ff::av_packet_alloc(),
                size: (width, height),
                pts: 0,
            };
            let c = &mut *encoder.context;
            c.width = width as c_int;
            c.height = height as c_int;
            c.pix_fmt = ff::AVPixelFormat::AV_PIX_FMT_YUV420P;
            c.time_base = ff::AVRational { num: 1, den: 1000 };
            c.max_b_frames = 0;
            // ffmpeg defaults to one thread, zerolatency then slices each picture across these.
            c.thread_count = 0;
            c.color_primaries = ff::AVColorPrimaries::AVCOL_PRI_BT709;
            c.color_trc = ff::AVColorTransferCharacteristic::AVCOL_TRC_BT709;
            c.colorspace = ff::AVColorSpace::AVCOL_SPC_BT709;
            c.color_range = ff::AVColorRange::AVCOL_RANGE_MPEG;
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

            Ok(encoder)
        }
    }

    /// The picture's Y, U and V planes for the next `encode`. `av_frame_make_writable` keeps
    /// what they held, so an unchanged region stays converted.
    pub fn planes(&mut self) -> Result<[Plane<'_>; 3]> {
        let (_, height) = self.size;

        unsafe {
            check(
                "av_frame_make_writable",
                ff::av_frame_make_writable(self.picture),
            )?;
            let p = &*self.picture;
            let plane = |i: usize, rows: u32| {
                let len = p.linesize[i] as usize * rows as usize;
                (
                    std::slice::from_raw_parts_mut(p.data[i], len),
                    p.linesize[i] as usize,
                )
            };
            Ok([plane(0, height), plane(1, height / 2), plane(2, height / 2)])
        }
    }

    /// Converts the `changed` rectangle of a BGRX picture, at least `size` large, as x, y, w, h,
    /// and all of it when that is `None`.
    pub fn convert(
        &mut self,
        bgrx: &[u8],
        stride: u32,
        changed: Option<(u32, u32, u32, u32)>,
    ) -> Result<()> {
        let (width, height) = self.size;
        let (left, top, across, down) = changed.unwrap_or((0, 0, width, height));
        let region = (
            (left & !1).min(width) as usize,
            (top & !1).min(height) as usize,
            (left + across).next_multiple_of(2).min(width) as usize,
            (top + down).next_multiple_of(2).min(height) as usize,
        );

        if (stride as usize) < width as usize * 4 || bgrx.len() < stride as usize * height as usize
        {
            bail!("a {} byte picture for {width}x{height}", bgrx.len());
        }

        to_i420(bgrx, stride as usize, region, self.planes()?);
        Ok(())
    }

    /// Encodes the planes into an Annex B access unit.
    pub fn encode(&mut self, keyframe: bool, millis: i64) -> Result<Option<(bool, Vec<u8>)>> {
        unsafe {
            let p = &mut *self.picture;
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

pub type Plane<'a> = (&'a mut [u8], usize);

/// BT.709 limited range, chroma averaged over each 2x2 block, for the even-aligned region
/// x0, y0, x1, y1. swscale has no NEON path for BGRX and took 37 ms a 1080p frame on
/// Cortex-A720.
fn to_i420(
    src: &[u8],
    stride: usize,
    (x0, y0, x1, y1): (usize, usize, usize, usize),
    planes: [Plane<'_>; 3],
) {
    const THREADS: usize = 4;
    let [(luma, ls), (cb, bs), (cr, rs)] = planes;
    let (first, pairs) = (y0 / 2, (y1 - y0) / 2);

    if pairs == 0 || x0 >= x1 {
        return;
    }

    let per = pairs.div_ceil(THREADS);

    thread::scope(|scope| {
        let chunks = luma[first * 2 * ls..]
            .chunks_mut(ls * 2 * per)
            .zip(cb[first * bs..].chunks_mut(bs * per))
            .zip(cr[first * rs..].chunks_mut(rs * per))
            .enumerate();

        for (part, ((luma_rows, cb_rows), cr_rows)) in chunks {
            if part * per >= pairs {
                break;
            }

            scope.spawn(move || {
                for pair in 0..(pairs - part * per).min(per) {
                    let row = (first + part * per + pair) * 2;

                    for col in (x0..x1).step_by(2) {
                        let (mut r_sum, mut g_sum, mut b_sum) = (0_i32, 0_i32, 0_i32);

                        for (dy, dx) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
                            let at = (row + dy) * stride + (col + dx) * 4;
                            let (blue, green, red) = (
                                i32::from(src[at]),
                                i32::from(src[at + 1]),
                                i32::from(src[at + 2]),
                            );
                            luma_rows[(pair * 2 + dy) * ls + col + dx] =
                                ((47 * red + 157 * green + 16 * blue + 128) >> 8) as u8 + 16;
                            r_sum += red;
                            g_sum += green;
                            b_sum += blue;
                        }

                        let (red, green, blue) = (r_sum >> 2, g_sum >> 2, b_sum >> 2);
                        cb_rows[pair * bs + col / 2] =
                            ((-26 * red - 87 * green + 112 * blue + 128) >> 8) as u8 ^ 0x80;
                        cr_rows[pair * rs + col / 2] =
                            ((112 * red - 102 * green - 10 * blue + 128) >> 8) as u8 ^ 0x80;
                    }
                }
            });
        }
    });
}
