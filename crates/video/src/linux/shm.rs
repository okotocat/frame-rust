//! Present a hardware-rendered video frame to a compositor without DMA-BUF import.
//! OpenGL reads directly into a free wl_shm buffer. The host dispatches releases.

use crate::error::{Result, VideoError};
use smithay_client_toolkit::shm::{
    Shm,
    slot::{Buffer, SlotPool},
};
use std::ffi::c_void;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use wayland_client::{
    Proxy,
    backend::{Backend, ObjectData, ObjectId, protocol::Message},
    protocol::{
        wl_callback::WlCallback,
        wl_shm::{Format, WlShm},
        wl_surface::{self, WlSurface},
    },
};

pub type Target = (WlSurface, WlShm);

type ReadPixels = unsafe extern "system" fn(i32, i32, i32, i32, u32, u32, i32, *mut c_void);
const MIN_SLOTS: usize = 3;
const GL_BGRA: u32 = 0x80e1;
const GL_UNSIGNED_BYTE: u32 = 0x1401;

fn render_error(err: impl std::fmt::Display) -> VideoError {
    VideoError::Render(format!("Plasma wallpaper buffers: {err}"))
}

pub(super) fn layout(width: u32, height: u32) -> Result<(i32, i32)> {
    let stride = width
        .checked_mul(4)
        .ok_or_else(|| render_error("stride overflow"))?;
    let len = stride
        .checked_mul(height)
        .ok_or_else(|| render_error("frame overflow"))?;
    // wl_shm_pool sizes and glReadnPixels' byte count are signed 32-bit.
    // SlotPool rounds each allocation up to a 64-byte boundary.
    const MAX_FRAME: usize = (i32::MAX as usize / MIN_SLOTS) & !63;
    if len == 0 || len as usize > MAX_FRAME {
        return Err(render_error("invalid buffer dimensions"));
    }
    Ok((stride as i32, len as i32))
}

// A hidden output can hold both the previous buffer and the next committed
// frame. Reserve enough address space for each output to do this independently.
// SlotPool uses a sparse mapping; present() fills the first free slot only.
fn pool_layout(bytes: usize, outputs: usize) -> Result<(usize, usize)> {
    let slots = outputs
        .checked_mul(2)
        .ok_or_else(|| render_error("too many outputs"))?
        .max(MIN_SLOTS);
    let len = bytes
        .checked_next_multiple_of(64)
        .and_then(|aligned| aligned.checked_mul(slots))
        .filter(|&len| len <= i32::MAX as usize)
        .ok_or_else(|| render_error("shared memory pool too large"))?;
    Ok((slots, len))
}

// Do not queue more frames on a mirror that Plasma has stopped painting.
// A frame callback paces that output only. SCTK tracks actual buffer releases
// separately, so a callback alone can never permit an early overwrite.
#[derive(Default)]
struct PendingFrame(AtomicBool);

impl ObjectData for PendingFrame {
    fn event(
        self: Arc<Self>,
        _: &Backend,
        _: Message<ObjectId, OwnedFd>,
    ) -> Option<Arc<dyn ObjectData>> {
        self.0.store(false, Ordering::Relaxed);
        None
    }

    fn destroyed(&self, _: ObjectId) {}
}

/// A bounded set of packed XRGB frames shared with the wallpaper compositor.
pub struct ShmBuffers {
    targets: Vec<Target>,
    pool: SlotPool,
    // One slot per frame, one independently released wl_buffer per output.
    buffers: Vec<Vec<Buffer>>,
    pending: Vec<Arc<PendingFrame>>,
    width: i32,
    height: i32,
    bytes: i32,
}

impl ShmBuffers {
    pub fn new(target: Target, width: u32, height: u32) -> Result<Self> {
        Self::new_mirrored(vec![target], width, height)
    }

    /// Shares each frame across distinct surfaces on one private Wayland connection.
    pub fn new_mirrored(targets: Vec<Target>, width: u32, height: u32) -> Result<Self> {
        let (stride, bytes) = layout(width, height)?;
        let (_, shm) = targets.first().ok_or_else(|| render_error("no surfaces"))?;
        let backend = shm
            .backend()
            .upgrade()
            .ok_or_else(|| render_error("display closed"))?;
        for (i, (surface, source)) in targets.iter().enumerate() {
            if source != shm
                || surface.backend().upgrade().as_ref() != Some(&backend)
                || !surface.is_alive()
                || !source.is_alive()
            {
                return Err(render_error("surfaces must share one live display"));
            }
            if targets[..i].iter().any(|(other, _)| other == surface) {
                return Err(render_error("duplicate surface"));
            }
        }
        let (slots, pool_len) = pool_layout(bytes as usize, targets.len())?;
        let mut pool = SlotPool::new(pool_len, &Shm::from(shm.clone())).map_err(render_error)?;
        let mut buffers = Vec::with_capacity(slots);
        for _ in 0..slots {
            let slot = pool.new_slot(bytes as usize).map_err(render_error)?;
            let mut frame = Vec::with_capacity(targets.len());
            for _ in &targets {
                frame.push(
                    pool.create_buffer_in(
                        &slot,
                        width as i32,
                        height as i32,
                        stride,
                        Format::Xrgb8888,
                    )
                    .map_err(render_error)?,
                );
            }
            buffers.push(frame);
        }
        let pending = if targets.len() > 1 {
            targets
                .iter()
                .map(|_| Arc::new(PendingFrame::default()))
                .collect()
        } else {
            Vec::new()
        };
        Ok(Self {
            targets,
            pool,
            buffers,
            pending,
            width: width as i32,
            height: height as i32,
            bytes,
        })
    }

    pub fn target(&self) -> Target {
        self.targets[0].clone()
    }

    pub fn targets(&self) -> Vec<Target> {
        self.targets.clone()
    }

    /// Never wait for a hidden desktop to release a buffer or grow the pool.
    pub fn present<E>(
        &mut self,
        write: impl FnOnce(&mut [u8]) -> std::result::Result<(), E>,
    ) -> std::result::Result<bool, E>
    where
        E: From<VideoError>,
    {
        let mut ready = self
            .targets
            .iter()
            .enumerate()
            .filter(|(i, (surface, _))| {
                self.pending
                    .get(*i)
                    .is_none_or(|p| !p.0.load(Ordering::Relaxed))
                    && surface.is_alive()
            })
            .peekable();
        if ready.peek().is_none() {
            return Ok(false);
        }
        for frame in &self.buffers {
            // Buffer::canvas checks the active count of the entire shared slot.
            let Some(canvas) = frame[0].canvas(&mut self.pool) else {
                continue;
            };
            write(canvas)?;
            let mut sent = false;
            for (i, (surface, _)) in ready {
                if let Some(pending) = self.pending.get(i) {
                    pending.0.store(true, Ordering::Relaxed);
                    if surface
                        .send_constructor::<WlCallback>(
                            wl_surface::Request::Frame {},
                            pending.clone(),
                        )
                        .is_err()
                    {
                        // This surface disappeared while we were reading back.
                        continue;
                    }
                }
                frame[i].attach_to(surface).map_err(render_error)?;
                surface.damage(0, 0, i32::MAX, i32::MAX);
                surface.commit();
                sent = true;
            }
            // All surfaces share one connection. The host retries a busy socket.
            if sent && let Some(backend) = self.targets[0].0.backend().upgrade() {
                let _ = backend.flush();
            }
            return Ok(sent);
        }
        Ok(false)
    }
}

pub(super) struct Presenter {
    frames: ShmBuffers,
    read_pixels: ReadPixels,
}

impl Presenter {
    pub(super) fn new(
        targets: Vec<Target>,
        width: u32,
        height: u32,
        egl: &khronos_egl::DynamicInstance<khronos_egl::EGL1_5>,
    ) -> Result<Self> {
        let read = egl
            .get_proc_address("glReadnPixels")
            .ok_or_else(|| render_error("missing glReadnPixels"))?;
        // SAFETY: The offscreen context is desktop OpenGL 4.5 or newer.
        let read_pixels = unsafe { std::mem::transmute::<extern "system" fn(), ReadPixels>(read) };
        Ok(Self {
            frames: ShmBuffers::new_mirrored(targets, width, height)?,
            read_pixels,
        })
    }

    pub(super) fn targets(&self) -> Vec<Target> {
        self.frames.targets()
    }

    pub(super) fn present(&mut self) -> Result<bool> {
        let (width, height, bytes) = (self.frames.width, self.frames.height, self.frames.bytes);
        self.frames.present(|canvas| {
            // SAFETY: mpv has returned with the pbuffer current and default GL pack
            // state. SCTK grants exclusive access until attach. The bounded read
            // writes at most width * height * 4 bytes, with row zero at the top
            // because the render call omitted the usual window Y flip.
            unsafe {
                (self.read_pixels)(
                    0,
                    0,
                    width,
                    height,
                    GL_BGRA,
                    GL_UNSIGNED_BYTE,
                    bytes,
                    canvas.as_mut_ptr().cast(),
                );
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use wayland_client::{
        Connection, delegate_noop,
        protocol::{wl_compositor::WlCompositor, wl_registry::WlRegistry},
    };

    struct TestClient;
    delegate_noop!(TestClient: ignore WlRegistry);
    delegate_noop!(TestClient: ignore WlCompositor);
    delegate_noop!(TestClient: ignore WlShm);
    delegate_noop!(TestClient: ignore WlSurface);

    // Only the client half is needed. The peer never reads pixels or sends
    // events, so the tests can model individual releases with deactivate().
    fn test_targets(count: usize) -> (Connection, UnixStream, Vec<Target>) {
        let (client, peer) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let queue = connection.new_event_queue::<TestClient>();
        let qh = queue.handle();
        let registry = connection.display().get_registry(&qh, ());
        let compositor = registry.bind::<WlCompositor, _, _>(1, 1, &qh, ());
        let shm = registry.bind::<WlShm, _, _>(2, 1, &qh, ());
        let targets = (0..count)
            .map(|_| (compositor.create_surface(&qh, ()), shm.clone()))
            .collect();
        (connection, peer, targets)
    }

    #[test]
    fn mirrors_share_slots_and_never_overwrite_an_active_buffer() {
        let (_connection, _peer, targets) = test_targets(2);
        assert!(ShmBuffers::new_mirrored(vec![], 3, 2).is_err());
        assert!(ShmBuffers::new_mirrored(vec![targets[0].clone(); 2], 3, 2).is_err());
        let mut frames = ShmBuffers::new_mirrored(targets, 3, 2).unwrap();
        assert_eq!(frames.pool.len(), 4 * 64);
        let pair = &frames.buffers[0];
        assert_ne!(pair[0].wl_buffer(), pair[1].wl_buffer());
        pair[0].activate().unwrap();
        pair[1].activate().unwrap();
        pair[0].deactivate().unwrap();
        assert!(pair[0].canvas(&mut frames.pool).is_none());
        pair[1].deactivate().unwrap();
        assert_eq!(pair[0].canvas(&mut frames.pool).unwrap().len(), 24);

        let mut reads = 0;
        assert!(
            frames
                .present::<VideoError>(|_| {
                    reads += 1;
                    Ok(())
                })
                .unwrap()
        );
        assert_eq!(reads, 1);
        assert!(frames.pending.iter().all(|p| p.0.load(Ordering::Relaxed)));
        assert!(
            !frames
                .present::<VideoError>(|_| panic!("both outputs hidden"))
                .unwrap()
        );

        // Only one output asks for the next frame. The first slot remains
        // protected and this output can still receive a different slot.
        frames.pending[0].0.store(false, Ordering::Relaxed);
        assert!(frames.present::<VideoError>(|_| Ok(())).unwrap());
        assert!(frames.buffers[1][0].slot().has_active_buffers());
    }

    #[test]
    fn two_hidden_mirrors_can_hold_different_frames_while_the_third_keeps_playing() {
        let (_connection, _peer, targets) = test_targets(3);
        let mut frames = ShmBuffers::new_mirrored(targets, 3, 2).unwrap();
        assert_eq!(frames.pool.len(), 6 * 64);
        assert!(frames.present::<VideoError>(|_| Ok(())).unwrap());
        // Output zero holds slot zero. Outputs one and two move to slot one.
        for i in [1, 2] {
            frames.buffers[0][i].deactivate().unwrap();
            frames.pending[i].0.store(false, Ordering::Relaxed);
        }
        assert!(frames.present::<VideoError>(|_| Ok(())).unwrap());
        // Output one now holds slot one. Only output two still paints. It
        // releases each old buffer after the next commit, so needs two slots.
        let mut previous = 1usize;
        for next in [2, 3].into_iter().cycle().take(12) {
            frames.pending[2].0.store(false, Ordering::Relaxed);
            assert!(frames.present::<VideoError>(|_| Ok(())).unwrap());
            frames.buffers[previous][2].deactivate().unwrap();
            assert!(frames.buffers[next][2].slot().has_active_buffers());
            previous = next;
        }
        assert!(frames.buffers[0][0].slot().has_active_buffers());
        assert!(frames.buffers[1][1].slot().has_active_buffers());
    }

    #[test]
    fn pool_size_includes_alignment_and_all_output_slots() {
        assert_eq!(pool_layout(24, 1).unwrap(), (3, 192));
        assert_eq!(pool_layout(68, 3).unwrap(), (6, 768));
        assert!(pool_layout(i32::MAX as usize / 6, 3).is_err());
        assert!(pool_layout(usize::MAX, 1).is_err());
        assert!(pool_layout(64, usize::MAX).is_err());
    }

    #[test]
    fn packed_frames_fit_the_wayland_pool() {
        assert_eq!(layout(1920, 1200).unwrap(), (7680, 9_216_000));
        assert!(layout(0, 1).is_err());
        assert!(layout(u32::MAX, 1).is_err());
        assert!(layout(16384, 16384).is_err());
    }
}
