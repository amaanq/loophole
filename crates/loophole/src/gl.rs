use std::collections::HashMap;
use std::ffi::{CStr, c_void};
use std::num::NonZeroU32;
use std::os::fd::AsRawFd as _;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use glow::HasContext as _;
use khronos_egl as egl;
use loophole_display::dmabuf::{BufferKey, Dmabuf};

const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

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

pub struct Texture {
    pub id: NonZeroU32,
    pub width: u32,
    pub height: u32,
    image: *mut c_void,
    last_used: Instant,
}

pub struct Canvas {
    pub id: NonZeroU32,
    pub width: u32,
    pub height: u32,
}

pub struct Gl {
    glow: glow::Context,
    // The library stays loaded while its function pointers are in use.
    _egl: egl::DynamicInstance<egl::EGL1_4>,
    display: *mut c_void,
    create_image: CreateImage,
    destroy_image: DestroyImage,
    image_target_texture: ImageTargetTexture,
    textures: HashMap<BufferKey, Texture>,
    canvas: Option<Canvas>,
}

impl Gl {
    pub fn new(get_proc_address: &dyn Fn(&CStr) -> *const c_void) -> Result<Self> {
        let egl = unsafe { egl::DynamicInstance::<egl::EGL1_4>::load_required() }
            .context("loading libEGL")?;

        let Some(display) = egl.get_current_display() else {
            bail!("the window has no EGL context (X11 with GLX?), the zero-copy display needs EGL");
        };

        let ext = |name: &str| {
            egl.get_proc_address(name)
                .with_context(|| format!("EGL has no {name}"))
        };
        let create_image = ext("eglCreateImageKHR")?;
        let destroy_image = ext("eglDestroyImageKHR")?;
        let target = get_proc_address(c"glEGLImageTargetTexture2DOES");

        if target.is_null() {
            bail!("GL has no glEGLImageTargetTexture2DOES");
        }

        let gl = unsafe { glow::Context::from_loader_function_cstr(|s| get_proc_address(s)) };

        Ok(Self {
            glow: gl,
            display: display.as_ptr(),
            create_image: unsafe {
                std::mem::transmute::<extern "system" fn(), CreateImage>(create_image)
            },
            destroy_image: unsafe {
                std::mem::transmute::<extern "system" fn(), DestroyImage>(destroy_image)
            },
            image_target_texture: unsafe {
                std::mem::transmute::<*const c_void, ImageTargetTexture>(target)
            },
            _egl: egl,
            textures: HashMap::new(),
            canvas: None,
        })
    }

    // Call with the context current.
    pub fn texture(&mut self, key: BufferKey, buf: &Dmabuf) -> Result<&Texture> {
        if !self.textures.contains_key(&key) {
            let t = self.import(buf)?;
            self.textures.insert(key, t);
        }

        let t = self.textures.get_mut(&key).expect("inserted above");
        t.last_used = Instant::now();
        Ok(t)
    }

    fn import(&mut self, buf: &Dmabuf) -> Result<Texture> {
        if buf.planes.is_empty() || buf.planes.len() > 4 {
            bail!("{} planes", buf.planes.len());
        }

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
            (self.create_image)(
                self.display,
                std::ptr::null_mut(),
                EGL_LINUX_DMA_BUF_EXT,
                std::ptr::null_mut(),
                attribs.as_ptr(),
            )
        };

        if image.is_null() {
            bail!(
                "eglCreateImageKHR refused the {}x{} dma-buf",
                buf.width,
                buf.height
            );
        }

        unsafe {
            let tex = match self.glow.create_texture() {
                Ok(t) => t,
                Err(e) => {
                    (self.destroy_image)(self.display, image);
                    bail!("glGenTextures: {e}");
                },
            };

            self.glow.bind_texture(glow::TEXTURE_2D, Some(tex));
            (self.image_target_texture)(glow::TEXTURE_2D, image);
            self.glow.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MIN_FILTER,
                glow::LINEAR as i32,
            );
            self.glow.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MAG_FILTER,
                glow::LINEAR as i32,
            );
            self.glow.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_WRAP_S,
                glow::CLAMP_TO_EDGE as i32,
            );
            self.glow.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_WRAP_T,
                glow::CLAMP_TO_EDGE as i32,
            );
            self.glow.bind_texture(glow::TEXTURE_2D, None);

            Ok(Texture {
                id: tex.0,
                width: buf.width,
                height: buf.height,
                image,
                last_used: Instant::now(),
            })
        }
    }

    /// A texture that frames in memory are drawn into, rectangle by rectangle. The pixels are
    /// BGRX in memory, and the swizzle shows them as RGB with full alpha.
    pub fn canvas(&mut self, width: u32, height: u32) -> Result<&Canvas> {
        if self
            .canvas
            .as_ref()
            .is_some_and(|c| (c.width, c.height) != (width, height))
        {
            self.drop_canvas();
        }

        if self.canvas.is_none() {
            let id = unsafe {
                let tex = self
                    .glow
                    .create_texture()
                    .map_err(|e| anyhow::anyhow!("glGenTextures: {e}"))?;
                self.glow.bind_texture(glow::TEXTURE_2D, Some(tex));
                self.glow.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA8 as i32,
                    width as i32,
                    height as i32,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(None),
                );

                for (name, value) in [
                    (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
                    (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
                    (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                    (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
                    (glow::TEXTURE_SWIZZLE_R, glow::BLUE),
                    (glow::TEXTURE_SWIZZLE_B, glow::RED),
                    (glow::TEXTURE_SWIZZLE_A, glow::ONE),
                ] {
                    self.glow
                        .tex_parameter_i32(glow::TEXTURE_2D, name, value as i32);
                }

                self.glow.bind_texture(glow::TEXTURE_2D, None);
                tex.0
            };

            self.canvas = Some(Canvas { id, width, height });
        }

        Ok(self.canvas.as_ref().expect("created above"))
    }

    pub fn draw(&self, rect: (u32, u32, u32, u32), data: &[u8], stride: u32) {
        let Some(canvas) = &self.canvas else { return };
        let (x, y, w, h) = rect;

        if x + w > canvas.width
            || y + h > canvas.height
            || data.len() < (y + h) as usize * stride as usize
        {
            return;
        }

        unsafe {
            self.glow
                .bind_texture(glow::TEXTURE_2D, Some(glow::NativeTexture(canvas.id)));
            self.glow
                .pixel_store_i32(glow::UNPACK_ROW_LENGTH, (stride / 4) as i32);
            self.glow
                .pixel_store_i32(glow::UNPACK_SKIP_PIXELS, x as i32);
            self.glow.pixel_store_i32(glow::UNPACK_SKIP_ROWS, y as i32);
            self.glow.tex_sub_image_2d(
                glow::TEXTURE_2D,
                0,
                x as i32,
                y as i32,
                w as i32,
                h as i32,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(data)),
            );

            for name in [
                glow::UNPACK_ROW_LENGTH,
                glow::UNPACK_SKIP_PIXELS,
                glow::UNPACK_SKIP_ROWS,
            ] {
                self.glow.pixel_store_i32(name, 0);
            }

            self.glow.bind_texture(glow::TEXTURE_2D, None);
        }
    }

    fn drop_canvas(&mut self) {
        if let Some(c) = self.canvas.take() {
            unsafe {
                self.glow.delete_texture(glow::NativeTexture(c.id));
            }
        }
    }

    pub fn evict(&mut self, keep: &[BufferKey], idle: Duration) {
        let now = Instant::now();
        let old: Vec<BufferKey> = self
            .textures
            .iter()
            .filter(|(k, t)| !keep.contains(k) && now - t.last_used > idle)
            .map(|(k, _)| *k)
            .collect();

        for k in old {
            if let Some(t) = self.textures.remove(&k) {
                self.delete(t);
            }
        }
    }

    pub fn clear(&mut self) {
        for (_, t) in std::mem::take(&mut self.textures) {
            self.delete(t);
        }

        self.drop_canvas();
    }

    fn delete(&self, t: Texture) {
        unsafe {
            self.glow.delete_texture(glow::NativeTexture(t.id));
            (self.destroy_image)(self.display, t.image);
        }
    }
}

impl Drop for Gl {
    fn drop(&mut self) {
        self.clear();
    }
}
