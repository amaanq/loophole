use std::os::fd::{AsFd as _, OwnedFd};
use std::os::unix::net::UnixStream;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::Result;
use async_channel::Sender;
use zbus::zvariant::Fd;

use crate::proxies::ConsoleProxy;

const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;
const DRM_FORMAT_MOD_LINEAR: u64 = 0;

pub struct Plane {
    pub fd: OwnedFd,
    pub offset: u32,
    pub stride: u32,
}

pub enum Frame {
    Dmabuf {
        planes: Vec<Plane>,
        width: u32,
        height: u32,
        fourcc: u32,
        modifier: u64,
        y0_top: bool,
    },
    Memory {
        width: u32,
        height: u32,
        stride: u32,
        data: Vec<u8>,
    },
}

pub struct CursorShape {
    pub width: i32,
    pub height: i32,
    pub hot_x: i32,
    pub hot_y: i32,
    pub data: Vec<u8>,
}

pub enum Event {
    Scanout(Frame),
    Update {
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        stride: u32,
        data: Option<Vec<u8>>,
    },
    Cursor(CursorShape),
    CursorSet {
        x: i32,
        y: i32,
        visible: bool,
    },
    Rejected(String),
    Clipboard(String),
}

#[derive(Clone)]
struct Listener {
    tx: Sender<Event>,
}

impl Listener {
    fn send(&self, e: Event) {
        let _ = self.tx.try_send(e);
    }
}

fn file_size(fd: &OwnedFd) -> Option<u64> {
    rustix::fs::seek(fd, rustix::fs::SeekFrom::End(0)).ok()
}

// Necessary, not sufficient, for a safe import: the buffer must also come with all its planes.
fn plausible(planes: &[Plane], height: u32) -> Result<(), String> {
    if planes.is_empty() || planes.len() > 4 {
        return Err(format!("{} planes", planes.len()));
    }

    for (i, p) in planes.iter().enumerate() {
        let size = file_size(&p.fd).ok_or("dma-buf size unknown")?;
        let need = u64::from(p.offset)
            + if i == 0 {
                u64::from(p.stride) * u64::from(height)
            } else {
                1
            };

        if p.stride == 0 || need > size {
            return Err(format!(
                "plane {i}: offset {} + {} rows of {} > {size} bytes",
                p.offset, height, p.stride
            ));
        }
    }

    Ok(())
}

#[zbus::interface(name = "org.qemu.Display1.Listener")]
impl Listener {
    fn scanout(
        &self,
        width: u32,
        height: u32,
        stride: u32,
        _pixman_format: u32,
        data: serde_bytes::ByteBuf,
    ) {
        self.send(Event::Scanout(Frame::Memory {
            width,
            height,
            stride,
            data: data.into_vec(),
        }));
    }

    fn update(
        &self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        stride: u32,
        _pixman_format: u32,
        data: serde_bytes::ByteBuf,
    ) {
        self.send(Event::Update {
            x,
            y,
            w: width,
            h: height,
            stride,
            data: Some(data.into_vec()),
        });
    }

    #[zbus(name = "ScanoutDMABUF")]
    fn scanout_dmabuf(
        &self,
        dmabuf: Fd<'_>,
        width: u32,
        height: u32,
        stride: u32,
        fourcc: u32,
        modifier: u64,
        y0_top: bool,
    ) -> zbus::fdo::Result<()> {
        if modifier != DRM_FORMAT_MOD_LINEAR && modifier != DRM_FORMAT_MOD_INVALID {
            self.send(Event::Rejected(format!(
                "single-plane scanout with modifier {modifier:#x}"
            )));
            return Ok(());
        }

        let fd = dmabuf
            .as_fd()
            .try_clone_to_owned()
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        let planes = vec![Plane {
            fd,
            offset: 0,
            stride,
        }];
        self.scanout_planes(planes, width, height, fourcc, modifier, y0_top);
        Ok(())
    }

    // QEMU processes no command of the GPU until a listener answers.
    #[zbus(name = "UpdateDMABUF")]
    fn update_dmabuf(&self, x: i32, y: i32, width: i32, height: i32) {
        self.send(Event::Update {
            x,
            y,
            w: width,
            h: height,
            stride: 0,
            data: None,
        });
    }

    #[expect(clippy::unused_self, reason = "zbus serves methods with a receiver")]
    fn disable(&self) {}

    fn mouse_set(&self, x: i32, y: i32, on: i32) {
        self.send(Event::CursorSet {
            x,
            y,
            visible: on != 0,
        });
    }

    fn cursor_define(
        &self,
        width: i32,
        height: i32,
        hot_x: i32,
        hot_y: i32,
        data: serde_bytes::ByteBuf,
    ) {
        self.send(Event::Cursor(CursorShape {
            width,
            height,
            hot_x,
            hot_y,
            data: data.into_vec(),
        }));
    }

    #[zbus(property)]
    #[expect(
        clippy::unused_self,
        reason = "zbus serves properties from methods with a receiver"
    )]
    fn interfaces(&self) -> Vec<String> {
        vec![
            "org.qemu.Display1.Listener".into(),
            "org.qemu.Display1.Listener.Unix.ScanoutDMABUF2".into(),
            "org.qemu.Display1.Listener.Unix.Map".into(),
        ]
    }
}

impl Listener {
    fn scanout_planes(
        &self,
        planes: Vec<Plane>,
        width: u32,
        height: u32,
        fourcc: u32,
        modifier: u64,
        y0_top: bool,
    ) {
        match plausible(&planes, height) {
            Ok(()) => self.send(Event::Scanout(Frame::Dmabuf {
                planes,
                width,
                height,
                fourcc,
                modifier,
                y0_top,
            })),
            Err(why) => self.send(Event::Rejected(format!("{width}x{height} dma-buf: {why}"))),
        }
    }
}

struct ListenerV2(Listener);

#[zbus::interface(name = "org.qemu.Display1.Listener.Unix.ScanoutDMABUF2")]
impl ListenerV2 {
    #[zbus(name = "ScanoutDMABUF2")]
    fn scanout_dmabuf2(
        &self,
        dmabuf: Vec<Fd<'_>>,
        _x: u32,
        _y: u32,
        width: u32,
        height: u32,
        offset: Vec<u32>,
        stride: Vec<u32>,
        num_planes: u32,
        fourcc: u32,
        _backing_width: u32,
        _backing_height: u32,
        modifier: u64,
        y0_top: bool,
    ) -> zbus::fdo::Result<()> {
        let n = num_planes as usize;

        if n == 0 || n > dmabuf.len() || n > offset.len() || n > stride.len() {
            self.0.send(Event::Rejected(format!(
                "inconsistent {num_planes}-plane scanout"
            )));
            return Ok(());
        }

        let mut planes = Vec::with_capacity(n);

        for i in 0..n {
            let fd = dmabuf[i]
                .as_fd()
                .try_clone_to_owned()
                .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
            planes.push(Plane {
                fd,
                offset: offset[i],
                stride: stride[i],
            });
        }

        self.0
            .scanout_planes(planes, width, height, fourcc, modifier, y0_top);

        Ok(())
    }
}

/// A guest surface QEMU shares as memory, mapped read-only.
struct Mapped {
    base: NonNull<u8>,
    len: usize,
    offset: usize,
    width: u32,
    height: u32,
    stride: u32,
}

// SAFETY: the mapping is only read, and only under the lock that owns it.
unsafe impl Send for Mapped {}

impl Drop for Mapped {
    fn drop(&mut self) {
        unsafe {
            let _ = rustix::mm::munmap(self.base.as_ptr().cast(), self.len);
        }
    }
}

impl Mapped {
    fn new(
        fd: &OwnedFd,
        offset: u32,
        width: u32,
        height: u32,
        stride: u32,
    ) -> Result<Self, String> {
        let len = file_size(fd).ok_or("surface size unknown")? as usize;
        let offset = offset as usize;

        if stride < width * 4 || offset + stride as usize * height as usize > len {
            return Err(format!(
                "{width}x{height} with stride {stride} past {len} bytes"
            ));
        }

        let base = unsafe {
            rustix::mm::mmap(
                std::ptr::null_mut(),
                len,
                rustix::mm::ProtFlags::READ,
                rustix::mm::MapFlags::SHARED,
                fd,
                0,
            )
        }
        .map_err(|e| format!("mapping the surface: {e}"))?;

        Ok(Self {
            base: NonNull::new(base.cast()).ok_or("mmap returned null")?,
            len,
            offset,
            width,
            height,
            stride,
        })
    }

    /// Copies the rows of a rectangle, clipped to the surface, packed at 4 bytes per pixel.
    fn rows(&self, x: i32, y: i32, w: i32, h: i32) -> Option<(u32, Vec<u8>)> {
        let clamp = |v: i32, max: u32| u32::try_from(v).unwrap_or(0).min(max);
        let (x0, y0) = (clamp(x, self.width), clamp(y, self.height));
        let (x1, y1) = (clamp(x + w, self.width), clamp(y + h, self.height));

        if x0 >= x1 || y0 >= y1 {
            return None;
        }

        let row = (x1 - x0) as usize * 4;
        let mut out = Vec::with_capacity(row * (y1 - y0) as usize);
        let surface =
            unsafe { std::slice::from_raw_parts(self.base.as_ptr().cast_const(), self.len) };

        for line in y0..y1 {
            let start = self.offset + line as usize * self.stride as usize + x0 as usize * 4;
            out.extend_from_slice(&surface[start..start + row]);
        }

        Some(((x1 - x0) * 4, out))
    }
}

struct ListenerMap {
    listener: Listener,
    surface: Arc<Mutex<Option<Mapped>>>,
}

#[zbus::interface(name = "org.qemu.Display1.Listener.Unix.Map")]
impl ListenerMap {
    fn scanout_map(
        &self,
        handle: Fd<'_>,
        offset: u32,
        width: u32,
        height: u32,
        stride: u32,
        _pixman_format: u32,
    ) -> zbus::fdo::Result<()> {
        let fd = handle
            .as_fd()
            .try_clone_to_owned()
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        let mut surface = self.surface.lock().unwrap_or_else(PoisonError::into_inner);
        *surface = None;

        match Mapped::new(&fd, offset, width, height, stride) {
            Ok(mapped) => {
                let w = width.min(i32::MAX as u32) as i32;
                let h = height.min(i32::MAX as u32) as i32;

                if let Some((stride, data)) = mapped.rows(0, 0, w, h) {
                    self.listener.send(Event::Scanout(Frame::Memory {
                        width,
                        height,
                        stride,
                        data,
                    }));
                }

                *surface = Some(mapped);
            },
            Err(why) => self
                .listener
                .send(Event::Rejected(format!("shared surface: {why}"))),
        }

        Ok(())
    }

    fn update_map(&self, x: i32, y: i32, width: i32, height: i32) {
        let surface = self.surface.lock().unwrap_or_else(PoisonError::into_inner);

        if let Some((stride, data)) = surface.as_ref().and_then(|m| m.rows(x, y, width, height)) {
            self.listener.send(Event::Update {
                x: x.max(0),
                y: y.max(0),
                w: (stride / 4) as i32,
                h: (data.len() / stride as usize) as i32,
                stride,
                data: Some(data),
            });
        }
    }
}

pub async fn register(console: &ConsoleProxy<'_>, tx: Sender<Event>) -> Result<zbus::Connection> {
    let (ours, theirs) = UnixStream::pair()?;
    console.register_listener(theirs.as_fd().into()).await?;
    let listener = Listener { tx };
    let conn = zbus::connection::Builder::async_io_unix_stream(ours)
        .p2p()
        .serve_at("/org/qemu/Display1/Listener", listener.clone())?
        .serve_at("/org/qemu/Display1/Listener", ListenerV2(listener.clone()))?
        .serve_at(
            "/org/qemu/Display1/Listener",
            ListenerMap {
                listener,
                surface: Arc::default(),
            },
        )?
        .build()
        .await?;

    Ok(conn)
}
