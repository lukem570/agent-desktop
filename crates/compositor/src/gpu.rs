//! Drawing on the GPU, and windows that apps draw into GPU memory (`linux-dmabuf`).

use std::{fs, path::Path};

use anyhow::{Context, Result, anyhow, bail, ensure};
use rustix::fs::{Mode, OFlags, open};
use smithay::{
    backend::{
        allocator::{Fourcc, dmabuf::Dmabuf},
        drm::{DrmDeviceFd, DrmNode},
        egl::{EGLContext, EGLDevice, EGLDisplay},
        renderer::{
            Bind, ExportMem, ImportAll, ImportDma, ImportMem, Offscreen, Renderer,
            damage::OutputDamageTracker,
            element::{RenderElement, surface::WaylandSurfaceRenderElement},
            gles::{GlesRenderbuffer, GlesRenderer},
            pixman::PixmanRenderer,
        },
    },
    delegate_dmabuf, delegate_drm_syncobj,
    desktop::{Space, Window, space::render_output},
    output::Output,
    reexports::{
        calloop::Interest,
        pixman,
        wayland_server::{DisplayHandle, Resource, protocol::wl_surface::WlSurface},
    },
    utils::{Buffer, DeviceFd, Rectangle, Size},
    wayland::{
        compositor::{
            BufferAssignment, CompositorHandler, SurfaceAttributes, add_blocker, with_states,
        },
        dmabuf::{
            DmabufFeedbackBuilder, DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier,
            get_dmabuf,
        },
        drm_syncobj::{
            DrmSyncobjCachedState, DrmSyncobjHandler, DrmSyncobjState, supports_syncobj_eventfd,
        },
    },
};

use crate::state::State;

const BACKGROUND: [f32; 4] = [0.15, 0.15, 0.15, 1.0];

/// Draws the screen. Only the GPU can read all buffers that apps draw into with OpenGL
/// or Vulkan, so with GPU support it draws everything.
pub(crate) enum ScreenRenderer {
    Cpu(Box<PixmanRenderer>),
    Gpu(Box<GlesRenderer>),
}

impl ScreenRenderer {
    pub fn cpu() -> Result<Self> {
        let renderer = PixmanRenderer::new().context("could not create the renderer")?;
        Ok(Self::Cpu(Box::new(renderer)))
    }

    /// The pixels of the screen, four bytes (R, G, B, unused) each.
    pub fn draw(&mut self, output: &Output, space: &Space<Window>) -> Result<Vec<u8>> {
        match self {
            Self::Cpu(renderer) => {
                draw::<_, pixman::Image<'static, 'static>>(&mut **renderer, output, space)
            }
            Self::Gpu(renderer) => draw::<_, GlesRenderbuffer>(&mut **renderer, output, space),
        }
    }

    /// Frees the GPU memory of buffers that apps have deleted.
    pub fn clean_up(&mut self) {
        if let Self::Gpu(renderer) = self
            && let Err(error) = renderer.cleanup_texture_cache()
        {
            tracing::warn!("could not free GPU memory: {error}");
        }
    }
}

fn draw<R, T>(renderer: &mut R, output: &Output, space: &Space<Window>) -> Result<Vec<u8>>
where
    R: Renderer + ImportAll + ImportMem + ExportMem + Offscreen<T> + Bind<T>,
    R::TextureId: Clone + 'static,
    R::Error: Send + Sync + 'static,
    WaylandSurfaceRenderElement<R>: RenderElement<R>,
{
    let size = output.current_mode().context("the screen has no size")?.size;
    let size = Size::<i32, Buffer>::from((size.w, size.h));
    let mut image = renderer.create_buffer(Fourcc::Abgr8888, size)?;
    let mut target = renderer.bind(&mut image)?;
    let mut damage = OutputDamageTracker::from_output(output);
    render_output::<_, WaylandSurfaceRenderElement<R>, _, _>(
        output,
        renderer,
        &mut target,
        1.0,
        0,
        [space],
        &[],
        &mut damage,
        BACKGROUND,
    )
    .map_err(|error| anyhow!("rendering failed: {error}"))?;
    let region = Rectangle::from_size(size);
    let mapping = renderer.copy_framebuffer(&target, region, Fourcc::Abgr8888)?;
    Ok(renderer.map_texture(&mapping)?.to_vec())
}

/// What is needed to accept the buffers of a GPU.
pub(crate) struct Gpu {
    pub renderer: ScreenRenderer,
    pub dmabuf: DmabufState,
    /// Lets apps tell when a buffer is ready. Not all drivers support it.
    pub syncobj: Option<DrmSyncobjState>,
}

impl Gpu {
    /// Opens the first GPU that works. `None` if this computer has none.
    pub fn open(display: &DisplayHandle) -> Result<Option<Self>> {
        if !has_gpu() {
            return Ok(None);
        }
        let mut devices: Vec<_> = EGLDevice::enumerate()
            .context("EGL does not work")?
            .filter(|device| !device.is_software())
            .filter_map(|device| Some((device.try_get_render_node().ok()??, device)))
            .collect();
        // On laptops with two GPUs, this is the one that saves power.
        devices.sort_by_key(|(node, _)| !is_boot_gpu(node));
        let mut result = Err(anyhow!("no driver found for the devices in /dev/dri"));
        for (node, device) in devices {
            result = Self::open_device(display, node, device);
            match &result {
                Ok(_) => {
                    tracing::info!("using the GPU {node}");
                    break;
                }
                Err(error) => tracing::debug!("cannot use the GPU {node}: {error:#}"),
            }
        }
        result.map(Some)
    }

    fn open_device(display: &DisplayHandle, node: DrmNode, device: EGLDevice) -> Result<Self> {
        // SAFETY: this program uses the display only through Smithay, on this thread.
        let egl = unsafe { EGLDisplay::new(device) }?;
        let context = EGLContext::new(&egl)?;
        // SAFETY: the context is new, so no other thread uses it.
        let renderer = unsafe { GlesRenderer::new(context) }?;
        ensure!(!renderer.is_software(), "the driver draws on the CPU");
        let formats = renderer.dmabuf_formats();
        if formats.iter().next().is_none() {
            bail!("the driver cannot share buffers");
        }

        let path = node.dev_path().context("the device has no file")?;
        let file = open(&path, OFlags::RDWR | OFlags::CLOEXEC, Mode::empty())
            .with_context(|| format!("could not open {}", path.display()))?;
        let file = DrmDeviceFd::new(DeviceFd::from(file));

        // Nothing below fails, so no global remains for a device that is not used.
        let feedback = DmabufFeedbackBuilder::new(node.dev_id(), formats).build()?;
        let mut dmabuf = DmabufState::new();
        dmabuf.create_global_with_default_feedback::<State>(display, &feedback);
        let syncobj =
            supports_syncobj_eventfd(&file).then(|| DrmSyncobjState::new::<State>(display, file));
        Ok(Self { renderer: ScreenRenderer::Gpu(Box::new(renderer)), dmabuf, syncobj })
    }
}

/// Whether there is a device that can draw. Virtual machines often have one that only
/// shows pictures.
fn has_gpu() -> bool {
    let files = fs::read_dir("/dev/dri").into_iter().flatten().flatten();
    files.into_iter().any(|file| file.file_name().to_string_lossy().starts_with("renderD"))
}

/// Whether the firmware used this GPU to start the computer.
fn is_boot_gpu(node: &DrmNode) -> bool {
    let device = format!("/sys/dev/char/{}:{}/device/boot_vga", node.major(), node.minor());
    fs::read_to_string(Path::new(&device)).is_ok_and(|value| value.trim() == "1")
}

impl State {
    /// Delays a commit until the GPU has finished drawing its buffer. Without this,
    /// screenshots could show half of a picture, or an old one.
    pub fn wait_for_gpu(&mut self, surface: &WlSurface) {
        let (dmabuf, ready) = with_states(surface, |states| {
            let mut attributes = states.cached_state.get::<SurfaceAttributes>();
            let dmabuf = match &attributes.pending().buffer {
                Some(BufferAssignment::NewBuffer(buffer)) => get_dmabuf(buffer).cloned().ok(),
                _ => None,
            };
            let mut sync = states.cached_state.get::<DrmSyncobjCachedState>();
            (dmabuf, sync.pending().acquire_point.clone())
        });
        let (Some(dmabuf), Some(client)) = (dmabuf, surface.client()) else { return };
        let resume = move |state: &mut State| {
            let display = state.display.clone();
            state.client_compositor_state(&client).blocker_cleared(state, &display);
        };
        if let Some(ready) = ready {
            match ready.generate_blocker() {
                Ok((blocker, source)) => {
                    let done = move |(), _: &mut (), state: &mut State| {
                        resume(state);
                        Ok(())
                    };
                    if self.handle.insert_source(source, done).is_ok() {
                        add_blocker(surface, blocker);
                    }
                }
                Err(error) => tracing::warn!("could not wait for the GPU: {error}"),
            }
        } else if let Ok((blocker, source)) = dmabuf.generate_blocker(Interest::READ) {
            // An error means that the buffer is ready already.
            let done = move |(), _: &mut Dmabuf, state: &mut State| {
                resume(state);
                Ok(())
            };
            if self.handle.insert_source(source, done).is_ok() {
                add_blocker(surface, blocker);
            }
        }
    }
}

impl DmabufHandler for State {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf
    }

    fn dmabuf_imported(&mut self, _: &DmabufGlobal, dmabuf: Dmabuf, notifier: ImportNotifier) {
        let ScreenRenderer::Gpu(renderer) = &mut self.renderer else {
            return notifier.failed();
        };
        match renderer.import_dmabuf(&dmabuf, None) {
            Ok(_) => {
                let _ = notifier.successful::<State>();
            }
            Err(error) => {
                tracing::debug!("refused a GPU buffer: {error}");
                notifier.failed();
            }
        }
    }
}

impl DrmSyncobjHandler for State {
    fn drm_syncobj_state(&mut self) -> Option<&mut DrmSyncobjState> {
        self.syncobj.as_mut()
    }
}

delegate_dmabuf!(State);
delegate_drm_syncobj!(State);
