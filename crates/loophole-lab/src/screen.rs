//! The guest's screen through QEMU's D-Bus display, and its keyboard and tablet through QMP.

use std::ffi::c_void;
use std::fs::File;
use std::io::BufWriter;
use std::os::fd::AsRawFd as _;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use async_io::Timer;
use futures_lite::future;
use glow::HasContext as _;
use khronos_egl as egl;
use loophole_display::dmabuf::Dmabuf;
use loophole_display::listener::Event;
use loophole_display::{Display, Source};
use loophole_vm::RunPaths;
use loophole_vm::qmp::{self, Command, InputEvent, InputKey, Qmp};

const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;
const EGL_PLATFORM_SURFACELESS_MESA: egl::Enum = 0x31DD;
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

pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

async fn attach(id: &str) -> Result<(Display, async_channel::Receiver<Event>)> {
    let stream = qmp::attach_display(&RunPaths::new(id).qmp())?;
    Display::connect(stream).await
}

/// Asks the guest's display driver to switch the desktop to `width` by `height`.
pub fn resize(id: &str, width: u32, height: u32) -> Result<()> {
    async_io::block_on(async {
        let (display, _events) = attach(id).await?;
        display.resize(width, height).await
    })
}

/// The guest's current picture. On attach QEMU sends its scanouts and then an update, and only
/// the scanout current at that update holds the desktop, so an earlier one can still be blank.
pub fn grab(id: &str) -> Result<Picture> {
    let (source, y0_top) = async_io::block_on(async {
        let (mut display, events) = attach(id).await?;
        let mut wait = Duration::from_secs(5);

        loop {
            let event = future::or(async { events.recv().await.ok() }, async {
                Timer::after(wait).await;
                None
            })
            .await;

            // An idle guest sends no update, so the last scanout stands.
            let Some(event) = event else {
                let source = display
                    .source
                    .take()
                    .context("QEMU sent no picture in 5 s")?;
                return Ok((source, display.y0_top));
            };

            let update = matches!(event, Event::Update { .. });
            let changed = display.event(event);

            if let Some(why) = changed.rejected {
                bail!("{why}");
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

/// Copies a GPU scanout into memory. Its tiled layout only makes sense to the GPU, so it is drawn
/// into a framebuffer and read back.
fn read_dmabuf(buf: &Dmabuf, y0_top: bool) -> Result<Picture> {
    if buf.planes.is_empty() || buf.planes.len() > 4 {
        bail!("a dma-buf with {} planes", buf.planes.len());
    }

    let egl = unsafe { egl::DynamicInstance::<egl::EGL1_5>::load_required() }
        .context("loading libEGL 1.5")?;
    let display = unsafe {
        egl.get_platform_display(
            EGL_PLATFORM_SURFACELESS_MESA,
            egl::DEFAULT_DISPLAY,
            &[egl::ATTRIB_NONE],
        )
    }
    .context("eglGetPlatformDisplay(surfaceless)")?;

    egl.initialize(display).context("eglInitialize")?;
    egl.bind_api(egl::OPENGL_API).context("eglBindAPI")?;
    let config = egl
        .choose_first_config(
            display,
            &[
                egl::SURFACE_TYPE,
                egl::PBUFFER_BIT,
                egl::RENDERABLE_TYPE,
                egl::OPENGL_BIT,
                egl::NONE,
            ],
        )?
        .context("EGL has no OpenGL config")?;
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
    Click(u32, u32, &'static str),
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
                    None | Some("left") => "left",
                    Some("right") => "right",
                    Some("middle") => "middle",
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

/// The QEMU qcode and shift state that type `c` on a US layout.
fn qcode(c: char) -> Option<(&'static str, bool)> {
    const PLAIN: &str = "abcdefghijklmnopqrstuvwxyz";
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

    if let Some(i) = PLAIN
        .find(c.to_ascii_lowercase())
        .filter(|_| c.is_ascii_alphabetic())
    {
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

fn key(name: &str, down: bool) -> InputEvent {
    InputEvent::Key {
        down,
        key: InputKey::Qcode(name.to_owned()),
    }
}

/// Sends `gestures` in order. Each one is its own QMP command, a few milliseconds apart, since
/// the guest's PS/2 keyboard buffer drops keys that arrive in one burst.
pub fn input(id: &str, screen: (u32, u32), gestures: &[Gesture]) -> Result<()> {
    let mut qmp = Qmp::connect(&RunPaths::new(id).qmp())?;
    let mut send = |events: Vec<InputEvent>| -> Result<()> {
        qmp.run(&Command::InputSendEvent { events })?;
        std::thread::sleep(Duration::from_millis(8));
        Ok(())
    };
    let scale = |value: u32, side: u32| {
        value.min(side.saturating_sub(1)) * 0x7fff / side.max(2).saturating_sub(1)
    };
    let at = |x: u32, y: u32| {
        vec![
            InputEvent::Abs {
                axis: "x",
                value: scale(x, screen.0),
            },
            InputEvent::Abs {
                axis: "y",
                value: scale(y, screen.1),
            },
        ]
    };

    for gesture in gestures {
        match gesture {
            Gesture::Key(name) => {
                send(vec![key(name, true)])?;
                send(vec![key(name, false)])?;
            },
            Gesture::Down(name) => send(vec![key(name, true)])?,
            Gesture::Up(name) => send(vec![key(name, false)])?,
            Gesture::Text(text) => {
                for c in text.chars() {
                    let (name, shift) =
                        qcode(c).with_context(|| format!("{c:?} has no key on a US layout"))?;

                    if shift {
                        send(vec![key("shift", true)])?;
                    }

                    send(vec![key(name, true)])?;
                    send(vec![key(name, false)])?;

                    if shift {
                        send(vec![key("shift", false)])?;
                    }
                }
            },
            Gesture::Move(x, y) => send(at(*x, *y))?,
            Gesture::Click(x, y, button) => {
                send(at(*x, *y))?;
                send(vec![InputEvent::Btn { down: true, button }])?;
                send(vec![InputEvent::Btn {
                    down: false,
                    button,
                }])?;
            },
            Gesture::Scroll(lines) => {
                let button = if *lines > 0 { "wheel-down" } else { "wheel-up" };

                for _ in 0..lines.unsigned_abs() {
                    send(vec![InputEvent::Btn { down: true, button }])?;
                    send(vec![InputEvent::Btn {
                        down: false,
                        button,
                    }])?;
                }
            },
        }
    }

    Ok(())
}

/// Forwards a guest TCP port to a free port on the host's 127.0.0.1.
pub fn forward(id: &str, host: u16, guest: u16) -> Result<()> {
    let mut qmp = Qmp::connect(&RunPaths::new(id).qmp())?;
    let said: String = qmp.execute(&Command::HumanMonitorCommand {
        command_line: format!("hostfwd_add net0 tcp:127.0.0.1:{host}-:{guest}"),
    })?;

    if !said.trim().is_empty() {
        bail!("hostfwd_add: {}", said.trim());
    }

    Ok(())
}
