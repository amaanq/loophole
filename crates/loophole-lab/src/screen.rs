//! The guest's screen and input, through QEMU's D-Bus display for a local VM and through
//! loophole-agent for one on another host.

use std::ffi::{CStr, c_char, c_void};
use std::fs::File;
use std::io::BufWriter;
use std::os::fd::AsRawFd as _;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use async_io::Timer;
use futures_lite::future;
use glow::HasContext as _;
use khronos_egl as egl;
use loophole_display::dmabuf::Dmabuf;
use loophole_display::input::Input;
use loophole_display::listener::Event;
use loophole_display::proxies::button;
use loophole_display::{Display, Source};
use loophole_vm::RunPaths;
use loophole_vm::qmp;

use crate::guest;
use crate::store::{Lease, Place};

const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;
const EGL_PLATFORM_DEVICE_EXT: egl::Enum = 0x313F;
const EGL_DRM_RENDER_NODE_FILE_EXT: i32 = 0x3377;
const EGL_LINUX_DMA_BUF_EXT: u32 = 0x3270;
const EGL_LINUX_DRM_FOURCC_EXT: i32 = 0x3271;
const PLANE_FD: [i32; 4] = [0x3272, 0x3275, 0x3278, 0x3440];
const PLANE_OFFSET: [i32; 4] = [0x3273, 0x3276, 0x3279, 0x3441];
const PLANE_PITCH: [i32; 4] = [0x3274, 0x3277, 0x327A, 0x3442];
const PLANE_MODIFIER_LO: [i32; 4] = [0x3443, 0x3445, 0x3447, 0x3449];
const PLANE_MODIFIER_HI: [i32; 4] = [0x3444, 0x3446, 0x3448, 0x344A];

type CreateImage = unsafe extern "system" fn(
    *mut c_void,
    *mut c_void,
    u32,
    *mut c_void,
    *const i32,
) -> *mut c_void;
type DestroyImage = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
type ImageTargetTexture = unsafe extern "system" fn(u32, *mut c_void);
type QueryDevices = unsafe extern "system" fn(i32, *mut *mut c_void, *mut i32) -> u32;
type QueryDeviceString = unsafe extern "system" fn(*mut c_void, i32) -> *const c_char;

pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

async fn attach(lease: &Lease) -> Result<(Display, async_channel::Receiver<Event>)> {
    match &lease.place {
        Place::Local => {
            let stream = qmp::attach_display(&RunPaths::new(&lease.id).qmp())?;
            Display::connect(stream).await
        },
        Place::Qemu { host, agent, .. } => Display::connect_agent(host, &[], *agent, false),
        Place::Tart { .. } => Display::connect_agent(
            &guest::target(lease),
            &guest::options(lease, "-p"),
            loophole_wire::PORT,
            false,
        ),
    }
}

/// Asks the guest to switch its desktop to `width` by `height`, then returns the size it shows,
/// retrying while a remote guest's agent starts.
pub fn settle(lease: &Lease, width: u32, height: u32, timeout: Duration) -> Result<(u32, u32)> {
    let deadline = Instant::now() + timeout;

    loop {
        let resized = async_io::block_on(async {
            let (display, _events) = attach(lease).await?;
            display.resize(width, height).await
        });

        let shown = resized.and_then(|()| {
            std::thread::sleep(Duration::from_secs(2));
            grab(lease).map(|p| (p.width, p.height))
        });

        match shown {
            Ok(size) => return Ok(size),
            Err(e) if Instant::now() > deadline => return Err(e),
            Err(_) => std::thread::sleep(Duration::from_secs(2)),
        }
    }
}

/// The guest's current picture. On attach QEMU sends its scanouts and then an update, and only
/// the scanout current at that update holds the desktop, so an earlier one can still be blank.
/// The agent's first frame on macOS can predate the last few seconds, so its newest frame once
/// the stream goes quiet stands, or after 3 s of a changing screen.
pub fn grab(lease: &Lease) -> Result<Picture> {
    let (source, y0_top) = async_io::block_on(async {
        let (mut display, events) = attach(lease).await?;
        let agent = display.console().is_none();
        let mut wait = Duration::from_secs(5);
        let mut latest = None;
        let give_up = Instant::now() + Duration::from_secs(3);

        loop {
            if agent && latest.is_some() && Instant::now() > give_up {
                return Ok((latest.take().expect("checked above"), false));
            }

            let event = future::or(async { events.recv().await.ok() }, async {
                Timer::after(wait).await;
                None
            })
            .await;

            // An idle guest sends no update, so the last scanout stands.
            let Some(event) = event else {
                let source = latest
                    .take()
                    .or_else(|| display.source.take())
                    .context("the guest sent no picture in 5 s")?;
                return Ok((source, display.y0_top));
            };

            let update = matches!(event, Event::Update { .. });
            let changed = display.event(event);

            if let Some(why) = changed.rejected {
                bail!("{why}");
            }

            if agent {
                if let Some(source) = display.source.take() {
                    latest = Some(source);
                    wait = Duration::from_millis(500);
                }

                continue;
            }

            if display.source.is_some() {
                wait = Duration::from_secs(1);
            }

            if update && let Some(source) = display.source.take() {
                return Ok((source, display.y0_top));
            }
        }
    })?;

    match source {
        Source::Memory {
            width,
            height,
            stride,
            data,
        } => {
            let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);

            for row in data.chunks(stride as usize).take(height as usize) {
                for pixel in row[..width as usize * 4].as_chunks::<4>().0 {
                    rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 255]);
                }
            }

            Ok(Picture {
                width,
                height,
                rgba,
            })
        },
        Source::Dmabuf { buf, .. } => read_dmabuf(&buf, y0_top),
    }
}

pub fn write_png(picture: &Picture, path: &Path) -> Result<()> {
    let file = File::create(path).with_context(|| format!("creating {}", path.display()))?;
    let mut encoder = png::Encoder::new(BufWriter::new(file), picture.width, picture.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(&picture.rgba)?;
    writer.finish()?;
    Ok(())
}

/// The EGL device for QEMU's render node. QEMU's scanouts carry no modifier, so their tiling is
/// only known to the GPU that drew them, and on a host with two GPUs Mesa's default may be the
/// other one.
fn device(egl: &egl::DynamicInstance<egl::EGL1_5>) -> Result<*mut c_void> {
    let nodes = loophole_vm::host::render_nodes();
    let node = loophole_vm::host::gpu(&nodes).context("no amdgpu render node")?;
    let ext = |name: &str| {
        egl.get_proc_address(name)
            .with_context(|| format!("EGL has no {name}"))
    };
    let query_devices = unsafe {
        std::mem::transmute::<extern "system" fn(), QueryDevices>(ext("eglQueryDevicesEXT")?)
    };
    let query_string = unsafe {
        std::mem::transmute::<extern "system" fn(), QueryDeviceString>(ext(
            "eglQueryDeviceStringEXT",
        )?)
    };

    let mut devices = [std::ptr::null_mut(); 16];
    let mut count = 0;

    if unsafe { query_devices(devices.len() as i32, devices.as_mut_ptr(), &raw mut count) } == 0 {
        bail!("eglQueryDevicesEXT failed");
    }

    devices[..count.max(0) as usize]
        .iter()
        .copied()
        .find(|&device| {
            let file = unsafe { query_string(device, EGL_DRM_RENDER_NODE_FILE_EXT) };
            !file.is_null()
                && unsafe { CStr::from_ptr(file) }.to_bytes()
                    == node.path.as_os_str().as_encoded_bytes()
        })
        .with_context(|| format!("EGL has no device for {}", node.path.display()))
}

/// Copies a GPU scanout into memory. Its tiled layout only makes sense to the GPU, so it is drawn
/// into a framebuffer and read back.
fn read_dmabuf(buf: &Dmabuf, y0_top: bool) -> Result<Picture> {
    if buf.planes.is_empty() || buf.planes.len() > 4 {
        bail!("a dma-buf with {} planes", buf.planes.len());
    }

    let egl = unsafe { egl::DynamicInstance::<egl::EGL1_5>::load_required() }
        .context("loading libEGL 1.5")?;
    let display = unsafe {
        egl.get_platform_display(EGL_PLATFORM_DEVICE_EXT, device(&egl)?, &[egl::ATTRIB_NONE])
    }
    .context("eglGetPlatformDisplay(device)")?;

    egl.initialize(display).context("eglInitialize")?;
    egl.bind_api(egl::OPENGL_API).context("eglBindAPI")?;
    // A device display has no configs, and the context needs none since it never draws to a
    // surface (EGL_KHR_no_config_context).
    let config = unsafe { egl::Config::from_ptr(std::ptr::null_mut()) };
    let context = egl
        .create_context(display, config, None, &[egl::NONE])
        .context("eglCreateContext")?;
    egl.make_current(display, None, None, Some(context))
        .context("eglMakeCurrent without a surface")?;

    let read = read_current(&egl, display, buf, y0_top);

    let _ = egl.make_current(display, None, None, None);
    let _ = egl.destroy_context(display, context);
    let _ = egl.terminate(display);
    read
}

fn read_current(
    egl: &egl::DynamicInstance<egl::EGL1_5>,
    display: egl::Display,
    buf: &Dmabuf,
    y0_top: bool,
) -> Result<Picture> {
    let ext = |name: &str| {
        egl.get_proc_address(name)
            .with_context(|| format!("EGL has no {name}"))
    };
    let create_image = unsafe {
        std::mem::transmute::<extern "system" fn(), CreateImage>(ext("eglCreateImageKHR")?)
    };
    let destroy_image = unsafe {
        std::mem::transmute::<extern "system" fn(), DestroyImage>(ext("eglDestroyImageKHR")?)
    };
    let image_target_texture = unsafe {
        std::mem::transmute::<extern "system" fn(), ImageTargetTexture>(ext(
            "glEGLImageTargetTexture2DOES",
        )?)
    };

    let mut attribs = vec![
        egl::WIDTH,
        buf.width as i32,
        egl::HEIGHT,
        buf.height as i32,
        EGL_LINUX_DRM_FOURCC_EXT,
        buf.fourcc as i32,
    ];

    for (i, (fd, offset, stride)) in buf.planes.iter().enumerate() {
        attribs.extend([
            PLANE_FD[i],
            fd.as_raw_fd(),
            PLANE_OFFSET[i],
            *offset as i32,
            PLANE_PITCH[i],
            *stride as i32,
        ]);

        if buf.modifier != DRM_FORMAT_MOD_INVALID {
            attribs.extend([
                PLANE_MODIFIER_LO[i],
                (buf.modifier & 0xffff_ffff) as u32 as i32,
                PLANE_MODIFIER_HI[i],
                (buf.modifier >> 32) as u32 as i32,
            ]);
        }
    }

    attribs.push(egl::NONE);

    let image = unsafe {
        create_image(
            display.as_ptr(),
            std::ptr::null_mut(),
            EGL_LINUX_DMA_BUF_EXT,
            std::ptr::null_mut(),
            attribs.as_ptr(),
        )
    };

    if image.is_null() {
        bail!(
            "eglCreateImageKHR refused the {}x{} dma-buf (fourcc {:#x}, modifier {:#x})",
            buf.width,
            buf.height,
            buf.fourcc,
            buf.modifier
        );
    }

    let gl = unsafe {
        glow::Context::from_loader_function(|name| {
            egl.get_proc_address(name)
                .map_or(std::ptr::null(), |f| f as *const c_void)
        })
    };
    let (width, height) = (buf.width, buf.height);
    let mut rgba = vec![0_u8; width as usize * height as usize * 4];

    let read = unsafe {
        let texture = gl
            .create_texture()
            .map_err(|e| anyhow!("glGenTextures: {e}"))?;
        gl.bind_texture(glow::TEXTURE_2D, Some(texture));
        image_target_texture(glow::TEXTURE_2D, image);
        let framebuffer = gl
            .create_framebuffer()
            .map_err(|e| anyhow!("glGenFramebuffers: {e}"))?;
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
        gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(texture),
            0,
        );
        let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);

        if status == glow::FRAMEBUFFER_COMPLETE {
            gl.pixel_store_i32(glow::PACK_ALIGNMENT, 1);
            gl.read_pixels(
                0,
                0,
                width as i32,
                height as i32,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelPackData::Slice(Some(&mut rgba)),
            );
        }

        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        gl.delete_framebuffer(framebuffer);
        gl.delete_texture(texture);
        destroy_image(display.as_ptr(), image);

        if status == glow::FRAMEBUFFER_COMPLETE {
            Ok(())
        } else {
            Err(anyhow!(
                "the dma-buf makes an incomplete framebuffer ({status:#x})"
            ))
        }
    };

    read?;

    // glReadPixels returns the buffer's first row first, which is the bottom of the picture when
    // QEMU says y0_top.
    if y0_top {
        let row = width as usize * 4;
        let rows: Vec<&[u8]> = rgba.chunks_exact(row).rev().collect();
        rgba = rows.concat();
    }

    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel[3] = 255;
    }

    Ok(Picture {
        width,
        height,
        rgba,
    })
}

/// One parsed `input` argument.
#[derive(Clone)]
pub enum Gesture {
    Key(String),
    Down(String),
    Up(String),
    Text(String),
    Move(u32, u32),
    Click(u32, u32, u32),
    Scroll(i32),
}

impl std::str::FromStr for Gesture {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (kind, rest) = text
            .split_once(':')
            .ok_or_else(|| format!("expected KIND:VALUE (not {text:?})"))?;
        let point = |rest: &str| -> Result<(u32, u32, Option<String>), String> {
            let mut parts = rest.split(',');
            let mut number = || {
                parts
                    .next()
                    .and_then(|p| p.trim().parse::<u32>().ok())
                    .ok_or_else(|| format!("expected X,Y in {text:?}"))
            };
            let (x, y) = (number()?, number()?);
            Ok((x, y, parts.next().map(str::to_owned)))
        };

        Ok(match kind {
            "key" => Self::Key(rest.to_owned()),
            "down" => Self::Down(rest.to_owned()),
            "up" => Self::Up(rest.to_owned()),
            "text" => Self::Text(rest.to_owned()),
            "move" => {
                let (x, y, _) = point(rest)?;
                Self::Move(x, y)
            },
            "click" => {
                let (x, y, button) = point(rest)?;
                let button = match button.as_deref() {
                    None | Some("left") => button::LEFT,
                    Some("right") => button::RIGHT,
                    Some("middle") => button::MIDDLE,
                    Some(other) => return Err(format!("no button {other:?}")),
                };
                Self::Click(x, y, button)
            },
            "scroll" => Self::Scroll(
                rest.parse()
                    .map_err(|_| format!("expected scroll:LINES (not {text:?})"))?,
            ),
            _ => return Err(format!("no input kind {kind:?}")),
        })
    }
}

/// The Linux evdev code of a key name. Names are QEMU's qcodes, so `ret`, `meta_l` and `a`.
fn evdev(name: &str) -> Option<u16> {
    const LETTERS: [u16; 26] = [
        30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17,
        45, 21, 44,
    ];
    const NAMED: [(&str, u16); 43] = [
        ("esc", 1),
        ("minus", 12),
        ("equal", 13),
        ("backspace", 14),
        ("tab", 15),
        ("bracket_left", 26),
        ("bracket_right", 27),
        ("ret", 28),
        ("ctrl", 29),
        ("semicolon", 39),
        ("apostrophe", 40),
        ("grave_accent", 41),
        ("shift", 42),
        ("backslash", 43),
        ("comma", 51),
        ("dot", 52),
        ("slash", 53),
        ("shift_r", 54),
        ("alt", 56),
        ("spc", 57),
        ("caps_lock", 58),
        ("f11", 87),
        ("f12", 88),
        ("ctrl_r", 97),
        ("alt_r", 100),
        ("home", 102),
        ("up", 103),
        ("pgup", 104),
        ("left", 105),
        ("right", 106),
        ("end", 107),
        ("down", 108),
        ("pgdn", 109),
        ("insert", 110),
        ("delete", 111),
        ("meta_l", 125),
        ("meta_r", 126),
        ("menu", 127),
        ("0", 11),
        ("print", 99),
        ("pause", 119),
        ("scroll_lock", 70),
        ("num_lock", 69),
    ];

    let mut chars = name.chars();

    if let (Some(c), None) = (chars.next(), chars.clone().next()) {
        if c.is_ascii_lowercase() {
            return Some(LETTERS[(c as u8 - b'a') as usize]);
        }

        if let Some(d @ 1..=9) = c.to_digit(10) {
            return Some(d as u16 + 1);
        }
    }

    if let Some(f) = name.strip_prefix('f').and_then(|n| n.parse::<u16>().ok())
        && (1..=10).contains(&f)
    {
        return Some(58 + f);
    }

    NAMED
        .iter()
        .find(|(n, _)| *n == name)
        .map(|&(_, code)| code)
}

/// The key and shift state that type `c` on a US layout.
fn typed(c: char) -> Option<(&'static str, bool)> {
    const LETTERS: [&str; 26] = [
        "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p", "q", "r",
        "s", "t", "u", "v", "w", "x", "y", "z",
    ];
    const DIGITS: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
    const SHIFTED_DIGITS: &str = ")!@#$%^&*(";
    const SYMBOLS: [(char, char, &str); 11] = [
        ('-', '_', "minus"),
        ('=', '+', "equal"),
        ('[', '{', "bracket_left"),
        (']', '}', "bracket_right"),
        ('\\', '|', "backslash"),
        (';', ':', "semicolon"),
        ('\'', '"', "apostrophe"),
        ('`', '~', "grave_accent"),
        (',', '<', "comma"),
        ('.', '>', "dot"),
        ('/', '?', "slash"),
    ];

    if c.is_ascii_alphabetic() {
        let i = (c.to_ascii_lowercase() as u8 - b'a') as usize;
        return Some((LETTERS[i], c.is_ascii_uppercase()));
    }

    if let Some(d) = c.to_digit(10) {
        return Some((DIGITS[d as usize], false));
    }

    if let Some(i) = SHIFTED_DIGITS.find(c) {
        return Some((DIGITS[i], true));
    }

    match c {
        ' ' => return Some(("spc", false)),
        '\n' => return Some(("ret", false)),
        '\t' => return Some(("tab", false)),
        _ => {},
    }

    SYMBOLS.iter().find_map(|&(plain, shifted, name)| {
        (c == plain || c == shifted).then_some((name, c == shifted))
    })
}

fn key(name: &str, down: bool) -> Result<Input> {
    let code = evdev(name).with_context(|| format!("no key named {name:?}"))?;
    Ok(Input::Key(code.into(), down))
}

/// The inputs of `gestures`, in order.
fn inputs(gestures: &[Gesture]) -> Result<Vec<Input>> {
    let mut out = Vec::new();

    for gesture in gestures {
        match gesture {
            Gesture::Key(name) => out.extend([key(name, true)?, key(name, false)?]),
            Gesture::Down(name) => out.push(key(name, true)?),
            Gesture::Up(name) => out.push(key(name, false)?),
            Gesture::Text(text) => {
                for c in text.chars() {
                    let (name, shift) =
                        typed(c).with_context(|| format!("{c:?} has no key on a US layout"))?;

                    if shift {
                        out.push(key("shift", true)?);
                    }

                    out.extend([key(name, true)?, key(name, false)?]);

                    if shift {
                        out.push(key("shift", false)?);
                    }
                }
            },
            Gesture::Move(x, y) => out.push(Input::Abs(*x, *y)),
            Gesture::Click(x, y, button) => out.extend([
                Input::Abs(*x, *y),
                Input::Button(*button, true),
                Input::Button(*button, false),
            ]),
            Gesture::Scroll(lines) => {
                let wheel = if *lines > 0 {
                    button::WHEEL_DOWN
                } else {
                    button::WHEEL_UP
                };

                for _ in 0..lines.unsigned_abs() {
                    out.extend([Input::Button(wheel, true), Input::Button(wheel, false)]);
                }
            },
        }
    }

    Ok(out)
}

/// Sends `gestures` in order, a few milliseconds apart, since a guest's PS/2 keyboard buffer
/// drops keys that arrive in one burst.
pub fn input(lease: &Lease, gestures: &[Gesture]) -> Result<()> {
    let inputs = inputs(gestures)?;

    async_io::block_on(async {
        let (display, _events) = attach(lease).await?;
        let mut sink = display.sink();

        for input in inputs {
            sink.send(input).await?;
            Timer::after(Duration::from_millis(8)).await;
        }

        // The agent writes from its own thread, so give it the last events before hanging up.
        if display.console().is_none() {
            Timer::after(Duration::from_millis(200)).await;
        }

        Ok(())
    })
}

/// Forwards a local VM's guest TCP port to `host` on this host's 127.0.0.1.
pub fn forward(id: &str, host: u16, guest: u16) -> Result<()> {
    let mut qmp = qmp::Qmp::connect(&RunPaths::new(id).qmp())?;
    let said: String = qmp.execute(&qmp::Command::HumanMonitorCommand {
        command_line: format!("hostfwd_add net0 tcp:127.0.0.1:{host}-:{guest}"),
    })?;

    if !said.trim().is_empty() {
        bail!("hostfwd_add: {}", said.trim());
    }

    Ok(())
}
