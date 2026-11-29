//! Turns QEMU's GL scanouts into I420 for x264. With gl=on, virgl's frames reach the agent as
//! dma-bufs in the GPU's own tiled layout, so the GPU converts them and only the planes come back.

use std::collections::HashMap;
use std::ffi::c_void;
use std::os::fd::AsRawFd as _;

use anyhow::{Context as _, Result, anyhow, bail};
use glow::HasContext as _;
use khronos_egl as egl;
use loophole_display::dmabuf::{BufferKey, Dmabuf};

use crate::encode::Plane;

const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;
const EGL_PLATFORM_SURFACELESS_MESA: egl::Enum = 0x31DD;
const EGL_LINUX_DMA_BUF_EXT: u32 = 0x3270;
const EGL_LINUX_DRM_FOURCC_EXT: i32 = 0x3271;
const PLANE_FD: [i32; 4] = [0x3272, 0x3275, 0x3278, 0x3440];
const PLANE_OFFSET: [i32; 4] = [0x3273, 0x3276, 0x3279, 0x3441];
const PLANE_PITCH: [i32; 4] = [0x3274, 0x3277, 0x327A, 0x3442];
const PLANE_MODIFIER_LO: [i32; 4] = [0x3443, 0x3445, 0x3447, 0x3449];
const PLANE_MODIFIER_HI: [i32; 4] = [0x3444, 0x3446, 0x3448, 0x344A];

// virgl flips between a few buffers, so the imports are kept.
const KEPT: usize = 4;

const VERTEX: &str = "#version 140
void main() {
    vec2 corner = vec2(float((gl_VertexID & 1) << 2), float((gl_VertexID & 2) << 1));
    gl_Position = vec4(corner - 1.0, 0.0, 1.0);
}";

// The same BT.709 limited-range integer coefficients as encode::to_i420. Measured with virgl on
// panfrost, row 0 of a y0_top=false scanout is the top of the picture.
const LUMA: &str = "#version 140
uniform sampler2D source;
uniform bool flip;
out float luma;
void main() {
    ivec2 at = ivec2(gl_FragCoord.xy);
    if (flip) at.y = textureSize(source, 0).y - 1 - at.y;
    vec3 c = texelFetch(source, at, 0).rgb;
    luma = dot(c, vec3(47.0, 157.0, 16.0)) / 256.0 + 16.0 / 255.0;
}";

const CHROMA: &str = "#version 140
uniform sampler2D source;
uniform bool flip;
out float cb;
out float cr;
void main() {
    ivec2 at = ivec2(gl_FragCoord.xy) * 2;
    int last = textureSize(source, 0).y - 1;
    vec3 sum = vec3(0.0);
    for (int dy = 0; dy < 2; dy++) {
        for (int dx = 0; dx < 2; dx++) {
            ivec2 texel = at + ivec2(dx, dy);
            if (flip) texel.y = last - texel.y;
            sum += texelFetch(source, texel, 0).rgb;
        }
    }
    vec3 c = sum / 4.0;
    cb = dot(c, vec3(-26.0, -87.0, 112.0)) / 256.0 + 128.0 / 255.0;
    cr = dot(c, vec3(112.0, -102.0, -10.0)) / 256.0 + 128.0 / 255.0;
}";

type CreateImage = unsafe extern "system" fn(
    *mut c_void,
    *mut c_void,
    u32,
    *mut c_void,
    *const i32,
) -> *mut c_void;
type DestroyImage = unsafe extern "system" fn(*mut c_void, *mut c_void) -> u32;
type ImageTargetTexture = unsafe extern "system" fn(u32, *mut c_void);

struct Import {
    image: *mut c_void,
    texture: glow::Texture,
}

/// The luma and two chroma render targets for one picture size.
struct Targets {
    size: (u32, u32),
    textures: [glow::Texture; 3],
    luma: glow::Framebuffer,
    chroma: glow::Framebuffer,
}

pub struct Readback {
    gl: glow::Context,
    egl: egl::DynamicInstance<egl::EGL1_5>,
    display: egl::Display,
    context: egl::Context,
    create_image: CreateImage,
    destroy_image: DestroyImage,
    image_target_texture: ImageTargetTexture,
    luma: glow::Program,
    chroma: glow::Program,
    vertices: glow::VertexArray,
    targets: Option<Targets>,
    imports: HashMap<BufferKey, Import>,
}

fn program(gl: &glow::Context, fragment: &str, outputs: &[&str]) -> Result<glow::Program> {
    unsafe {
        let program = gl
            .create_program()
            .map_err(|e| anyhow!("glCreateProgram: {e}"))?;
        let mut shaders = Vec::new();

        for (kind, source) in [
            (glow::VERTEX_SHADER, VERTEX),
            (glow::FRAGMENT_SHADER, fragment),
        ] {
            let shader = gl
                .create_shader(kind)
                .map_err(|e| anyhow!("glCreateShader: {e}"))?;
            gl.shader_source(shader, source);
            gl.compile_shader(shader);

            if !gl.get_shader_compile_status(shader) {
                bail!("compiling a shader: {}", gl.get_shader_info_log(shader));
            }

            gl.attach_shader(program, shader);
            shaders.push(shader);
        }

        for (i, name) in outputs.iter().enumerate() {
            gl.bind_frag_data_location(program, i as u32, name);
        }

        gl.link_program(program);

        for shader in shaders {
            gl.detach_shader(program, shader);
            gl.delete_shader(shader);
        }

        if !gl.get_program_link_status(program) {
            bail!("linking a shader: {}", gl.get_program_info_log(program));
        }

        gl.use_program(Some(program));
        let source = gl.get_uniform_location(program, "source");
        gl.uniform_1_i32(source.as_ref(), 0);
        Ok(program)
    }
}

impl Readback {
    pub fn new() -> Result<Self> {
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

        let ext = |name: &str| {
            egl.get_proc_address(name)
                .with_context(|| format!("EGL has no {name}"))
        };
        let create_image = ext("eglCreateImageKHR")?;
        let destroy_image = ext("eglDestroyImageKHR")?;
        let image_target_texture = ext("glEGLImageTargetTexture2DOES")?;

        let gl = unsafe {
            glow::Context::from_loader_function(|name| {
                egl.get_proc_address(name)
                    .map_or(std::ptr::null(), |f| f as *const c_void)
            })
        };
        let luma = program(&gl, LUMA, &["luma"])?;
        let chroma = program(&gl, CHROMA, &["cb", "cr"])?;
        let vertices =
            unsafe { gl.create_vertex_array() }.map_err(|e| anyhow!("glGenVertexArrays: {e}"))?;

        Ok(Self {
            gl,
            display,
            context,
            create_image: unsafe {
                std::mem::transmute::<extern "system" fn(), CreateImage>(create_image)
            },
            destroy_image: unsafe {
                std::mem::transmute::<extern "system" fn(), DestroyImage>(destroy_image)
            },
            image_target_texture: unsafe {
                std::mem::transmute::<extern "system" fn(), ImageTargetTexture>(
                    image_target_texture,
                )
            },
            egl,
            luma,
            chroma,
            vertices,
            targets: None,
            imports: HashMap::new(),
        })
    }

    /// Converts the scanout into `planes`, the encoder's Y, U and V, which cover `size`.
    pub fn read(
        &mut self,
        key: Option<BufferKey>,
        buf: &Dmabuf,
        y0_top: bool,
        size: (u32, u32),
        planes: [Plane<'_>; 3],
    ) -> Result<()> {
        let cached = key
            .and_then(|found| self.imports.get(&found))
            .map(|import| import.texture);
        let fresh = if cached.is_some() {
            None
        } else {
            Some(self.import(buf)?)
        };
        let texture = cached
            .or_else(|| fresh.as_ref().map(|import| import.texture))
            .expect("one is set");

        let drawn = self.draw(texture, y0_top, size, planes);

        match (key, fresh) {
            (Some(found), Some(import)) => {
                if self.imports.len() >= KEPT {
                    self.forget();
                }

                self.imports.insert(found, import);
            },
            (None, Some(import)) => self.release(&import),
            (_, None) => {},
        }

        drawn
    }

    fn draw(
        &mut self,
        texture: glow::Texture,
        y0_top: bool,
        size: (u32, u32),
        planes: [Plane<'_>; 3],
    ) -> Result<()> {
        if self.targets.as_ref().is_none_or(|t| t.size != size) {
            self.drop_targets();
            self.targets = Some(self.make_targets(size)?);
        }

        let targets = self.targets.as_ref().expect("made above");
        let (width, height) = (size.0 as i32, size.1 as i32);
        let [(luma, luma_pitch), (blue, blue_pitch), (red, red_pitch)] = planes;

        unsafe {
            let gl = &self.gl;
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            gl.bind_vertex_array(Some(self.vertices));
            gl.pixel_store_i32(glow::PACK_ALIGNMENT, 1);

            for (program, framebuffer, across, down) in [
                (self.luma, targets.luma, width, height),
                (self.chroma, targets.chroma, width / 2, height / 2),
            ] {
                gl.use_program(Some(program));
                let flip = gl.get_uniform_location(program, "flip");
                gl.uniform_1_i32(flip.as_ref(), i32::from(y0_top));
                gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
                gl.viewport(0, 0, across, down);
                gl.draw_arrays(glow::TRIANGLES, 0, 3);
            }

            let reads = [
                (targets.luma, 0, luma, luma_pitch, width, height),
                (targets.chroma, 0, blue, blue_pitch, width / 2, height / 2),
                (targets.chroma, 1, red, red_pitch, width / 2, height / 2),
            ];

            for (framebuffer, attachment, plane, pitch, across, down) in reads {
                gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(framebuffer));
                gl.read_buffer(glow::COLOR_ATTACHMENT0 + attachment);
                gl.pixel_store_i32(glow::PACK_ROW_LENGTH, pitch as i32);
                gl.read_pixels(
                    0,
                    0,
                    across,
                    down,
                    glow::RED,
                    glow::UNSIGNED_BYTE,
                    glow::PixelPackData::Slice(Some(plane)),
                );
            }

            gl.pixel_store_i32(glow::PACK_ROW_LENGTH, 0);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            gl.bind_texture(glow::TEXTURE_2D, None);

            let error = gl.get_error();

            if error != glow::NO_ERROR {
                bail!("converting the scanout: GL error {error:#x}");
            }
        }

        Ok(())
    }

    fn make_targets(&self, size: (u32, u32)) -> Result<Targets> {
        let gl = &self.gl;
        let (width, height) = (size.0 as i32, size.1 as i32);

        unsafe {
            let mut textures = Vec::with_capacity(3);

            for (across, down) in [
                (width, height),
                (width / 2, height / 2),
                (width / 2, height / 2),
            ] {
                let texture = gl
                    .create_texture()
                    .map_err(|e| anyhow!("glGenTextures: {e}"))?;
                gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                gl.tex_storage_2d(glow::TEXTURE_2D, 1, glow::R8, across, down);
                textures.push(texture);
            }

            gl.bind_texture(glow::TEXTURE_2D, None);
            let textures: [glow::Texture; 3] = textures.try_into().expect("three made above");

            let luma = gl
                .create_framebuffer()
                .map_err(|e| anyhow!("glGenFramebuffers: {e}"))?;
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(luma));
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(textures[0]),
                0,
            );

            let chroma = gl
                .create_framebuffer()
                .map_err(|e| anyhow!("glGenFramebuffers: {e}"))?;
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(chroma));

            for (i, texture) in textures[1..].iter().enumerate() {
                gl.framebuffer_texture_2d(
                    glow::FRAMEBUFFER,
                    glow::COLOR_ATTACHMENT0 + i as u32,
                    glow::TEXTURE_2D,
                    Some(*texture),
                    0,
                );
            }

            gl.draw_buffers(&[glow::COLOR_ATTACHMENT0, glow::COLOR_ATTACHMENT1]);

            let targets = Targets {
                size,
                textures,
                luma,
                chroma,
            };

            for framebuffer in [luma, chroma] {
                gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
                let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);

                if status != glow::FRAMEBUFFER_COMPLETE {
                    gl.bind_framebuffer(glow::FRAMEBUFFER, None);
                    self.delete_targets(&targets);
                    bail!("an incomplete {width}x{height} framebuffer ({status:#x})");
                }
            }

            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            Ok(targets)
        }
    }

    fn import(&self, buf: &Dmabuf) -> Result<Import> {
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
                self.display.as_ptr(),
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

        unsafe {
            let texture = match self.gl.create_texture() {
                Ok(t) => t,
                Err(e) => {
                    (self.destroy_image)(self.display.as_ptr(), image);
                    bail!("glGenTextures: {e}");
                },
            };

            self.gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            (self.image_target_texture)(glow::TEXTURE_2D, image);
            // texelFetch reads nothing from a texture that is incomplete without mipmaps.
            self.gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MIN_FILTER,
                glow::NEAREST as i32,
            );
            self.gl.bind_texture(glow::TEXTURE_2D, None);
            Ok(Import { image, texture })
        }
    }

    fn release(&self, import: &Import) {
        unsafe {
            self.gl.delete_texture(import.texture);
            (self.destroy_image)(self.display.as_ptr(), import.image);
        }
    }

    fn forget(&mut self) {
        for (_, import) in std::mem::take(&mut self.imports) {
            self.release(&import);
        }
    }

    fn delete_targets(&self, targets: &Targets) {
        unsafe {
            self.gl.delete_framebuffer(targets.luma);
            self.gl.delete_framebuffer(targets.chroma);

            for texture in targets.textures {
                self.gl.delete_texture(texture);
            }
        }
    }

    fn drop_targets(&mut self) {
        if let Some(targets) = self.targets.take() {
            self.delete_targets(&targets);
        }
    }
}

impl Drop for Readback {
    fn drop(&mut self) {
        self.forget();
        self.drop_targets();

        unsafe {
            self.gl.delete_vertex_array(self.vertices);
            self.gl.delete_program(self.luma);
            self.gl.delete_program(self.chroma);
        }

        let _ = self.egl.make_current(self.display, None, None, None);
        let _ = self.egl.destroy_context(self.display, self.context);
        let _ = self.egl.terminate(self.display);
    }
}
