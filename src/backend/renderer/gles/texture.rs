use ffi::Gles2;

use super::*;
use std::{
    sync::{Arc, Condvar, Mutex},
    thread::ThreadId,
    time::{Duration, Instant},
};

/// For how long an unfinished frame of another renderer is waited for.
const LONGEST: Duration = Duration::from_millis(500);

/// A handle to a GLES texture
///
/// The texture can be used with the same [`GlesRenderer`] it was created with, or one using a
/// shared [`EGLContext`].
#[derive(Debug, Clone)]
pub struct GlesTexture(pub(super) Arc<GlesTextureInternal>);

impl GlesTexture {
    /// Create a GlesTexture from a raw gl texture id.
    ///
    /// It is expected to not be external or y_inverted.
    ///
    /// Ownership over the texture is taken by the renderer, you should not free the texture yourself.
    ///
    /// # Safety
    ///
    /// The renderer cannot make sure `tex` is a valid texture id.
    pub unsafe fn from_raw(
        renderer: &GlesRenderer,
        internal_format: Option<ffi::types::GLenum>,
        opaque: bool,
        tex: ffi::types::GLuint,
        size: Size<i32, BufferCoord>,
    ) -> GlesTexture {
        GlesTexture(Arc::new(GlesTextureInternal {
            texture: tex,
            sync: RwLock::default(),
            readers: Readers::default(),
            format: internal_format,
            has_alpha: !opaque,
            is_external: false,
            y_inverted: false,
            size,
            egl_images: None,
            destruction_callback_sender: renderer.gles_cleanup().sender.clone(),
            fbo: Mutex::new(None),
        }))
    }

    /// OpenGL texture id of this texture
    ///
    /// This id will become invalid, when the GlesTexture is dropped and does not transfer ownership.
    pub fn tex_id(&self) -> ffi::types::GLuint {
        self.0.texture
    }

    /// Whether the texture is upside down
    pub fn is_y_inverted(&self) -> bool {
        self.0.y_inverted
    }

    #[cfg(test)]
    pub(super) fn fences(&self) -> Vec<Arc<ReadSync>> {
        self.0.readers.syncs.lock().unwrap().clone()
    }

    /// Whether this is the only reference to this texture (strong or weak)
    ///
    /// Note that this tracks only references to this Smithay object (that you can get by cloning
    /// it). If you make a reference via OpenGL directly somehow, you need to keep track of it on
    /// your own.
    pub fn is_unique_reference(&mut self) -> bool {
        Arc::get_mut(&mut self.0).is_some()
    }
}

/// Says when the GPU is done with all that a frame has read. The textures of that frame share it.
#[derive(Debug)]
pub(super) struct ReadSync {
    sync: ffi::types::GLsync,
    renderer: usize,
    destruction_callback_sender: Sender<CleanupResource>,
}
unsafe impl Send for ReadSync {}
unsafe impl Sync for ReadSync {}

impl Drop for ReadSync {
    fn drop(&mut self) {
        let _ = self
            .destruction_callback_sender
            .send(CleanupResource::Sync(self.sync as *const _));
    }
}

impl ReadSync {
    /// One fence for a frame, and not one for each texture: a driver for a tiled GPU gives it what was drawn
    /// so far with each fence, and lets the work of others between the parts.
    pub(super) fn for_frame(
        textures: &[GlesTexture],
        renderer: usize,
        destruction_callback_sender: Sender<CleanupResource>,
        gl: &Gles2,
    ) {
        if textures.is_empty() {
            return;
        }
        let sync = unsafe { gl.FenceSync(ffi::SYNC_GPU_COMMANDS_COMPLETE, 0) };
        if sync.is_null() {
            unsafe { gl.Finish() };
            return Self::none(textures, renderer);
        }
        let sync = Arc::new(ReadSync {
            sync,
            renderer,
            destruction_callback_sender,
        });
        for texture in textures {
            texture.0.readers.end(renderer, Some(sync.clone()));
        }
    }

    /// The frame is over, and there is nothing to wait for.
    pub(super) fn none(textures: &[GlesTexture], renderer: usize) {
        for texture in textures {
            texture.0.readers.end(renderer, None);
        }
    }
}

/// What reads a texture.
#[derive(Debug, Default)]
pub(super) struct Readers {
    /// Of the last frame of each renderer that is finished. One only says something of its own renderer's commands.
    syncs: Mutex<Vec<Arc<ReadSync>>>,
    /// The unfinished ones, by renderer and thread. Nothing else tells of them until they have their fence.
    frames: Mutex<Vec<(usize, ThreadId)>>,
    finished: Condvar,
}

impl Readers {
    fn any_but(&self, renderer: usize) -> bool {
        Self::others(&self.frames.lock().unwrap(), renderer)
    }

    fn others(frames: &[(usize, ThreadId)], renderer: usize) -> bool {
        frames.iter().any(|(other, _)| *other != renderer)
    }

    pub(super) fn begin(&self, renderer: usize) {
        self.frames
            .lock()
            .unwrap()
            .push((renderer, std::thread::current().id()));
    }

    fn end(&self, renderer: usize, sync: Option<Arc<ReadSync>>) {
        if let Some(sync) = sync {
            let mut syncs = self.syncs.lock().unwrap();
            syncs.retain(|old| old.renderer != renderer);
            syncs.push(sync);
        }
        let mut frames = self.frames.lock().unwrap();
        if let Some(index) = frames.iter().position(|(other, _)| *other == renderer) {
            frames.swap_remove(index);
        }
        self.finished.notify_all();
    }

    /// A frame takes the processor a few milliseconds, but one can also be kept for long, or its thread may need what this one
    /// holds. One of this thread can not finish while it waits.
    fn wait(&self, renderer: usize, until: Instant) -> Result<(), GlesError> {
        let own = std::thread::current().id();
        let frames = self.frames.lock().unwrap();
        if frames
            .iter()
            .any(|(other, thread)| *other != renderer && *thread == own)
        {
            return Err(GlesError::TextureInUse);
        }
        let left = until.saturating_duration_since(Instant::now());
        let (_unused, waited) = self
            .finished
            .wait_timeout_while(frames, left, |frames| Self::others(frames, renderer))
            .unwrap();
        if waited.timed_out() {
            return Err(GlesError::TextureInUse);
        }
        Ok(())
    }
}

impl GlesTextureInternal {
    /// For writing to the texture, once no unfinished frame of another renderer reads it.
    pub(super) fn sync_for_write(
        &self,
        renderer: usize,
    ) -> Result<RwLockWriteGuard<'_, TextureSync>, GlesError> {
        let until = Instant::now() + LONGEST;
        loop {
            self.readers.wait(renderer, until)?;
            let sync = self.sync.write().unwrap();
            if !self.readers.any_but(renderer) {
                return Ok(sync);
            }
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct TextureSync {
    write_sync: Mutex<Option<ffi::types::GLsync>>,
}

unsafe fn wait_for_syncpoint(sync: &mut Option<ffi::types::GLsync>, gl: &Gles2) {
    if let Some(sync_obj) = *sync {
        match gl.ClientWaitSync(sync_obj, 0, 0) {
            ffi::ALREADY_SIGNALED | ffi::CONDITION_SATISFIED => {
                let _ = sync.take();
                gl.DeleteSync(sync_obj);
            }
            _ => {
                gl.WaitSync(sync_obj, 0, ffi::TIMEOUT_IGNORED);
            }
        };
    }
}

impl TextureSync {
    pub(super) fn wait_for_upload(&self, gl: &Gles2) {
        unsafe {
            wait_for_syncpoint(&mut self.write_sync.lock().unwrap(), gl);
        }
    }

    pub(super) fn wait_for_all(&mut self, readers: &Readers, gl: &Gles2) {
        unsafe {
            readers
                .syncs
                .lock()
                .unwrap()
                .retain(|read| match gl.ClientWaitSync(read.sync, 0, 0) {
                    ffi::ALREADY_SIGNALED | ffi::CONDITION_SATISFIED => false,
                    _ => {
                        gl.WaitSync(read.sync, 0, ffi::TIMEOUT_IGNORED);
                        true
                    }
                });
            wait_for_syncpoint(self.write_sync.get_mut().unwrap(), gl);
        }
    }

    pub(super) fn update_write(&mut self, gl: &Gles2) {
        let write_sync = self.write_sync.get_mut().unwrap();
        if let Some(old) = write_sync.take() {
            unsafe {
                gl.WaitSync(old, 0, ffi::TIMEOUT_IGNORED);
                gl.DeleteSync(old);
            };
        }

        *write_sync = Some(unsafe { gl.FenceSync(ffi::SYNC_GPU_COMMANDS_COMPLETE, 0) });
    }
}

#[derive(Debug)]
pub(super) struct GlesTextureInternal {
    pub(super) texture: ffi::types::GLuint,
    pub(super) sync: RwLock<TextureSync>,
    pub(super) readers: Readers,
    pub(super) format: Option<ffi::types::GLenum>,
    pub(super) has_alpha: bool,
    pub(super) is_external: bool,
    pub(super) y_inverted: bool,
    pub(super) size: Size<i32, BufferCoord>,
    pub(super) egl_images: Option<Vec<EGLImage>>,
    pub(super) destruction_callback_sender: Sender<CleanupResource>,
    /// Made by the first bind and kept until the texture goes: NVIDIA's driver waits in
    /// glDeleteFramebuffers until the GPU is done with the framebuffer.
    pub(super) fbo: Mutex<Option<TextureFbo>>,
}
unsafe impl Send for GlesTextureInternal {}
unsafe impl Sync for GlesTextureInternal {}

impl Drop for GlesTextureInternal {
    fn drop(&mut self) {
        let _ = self
            .destruction_callback_sender
            .send(CleanupResource::Texture(self.texture));
        let mut sync = self.sync.write().unwrap();
        if let Some(sync) = sync.write_sync.get_mut().unwrap().take() {
            let _ = self
                .destruction_callback_sender
                .send(CleanupResource::Sync(sync as *const _));
        }
        if let Some(images) = self.egl_images.take() {
            for image in images {
                let _ = self
                    .destruction_callback_sender
                    .send(CleanupResource::EGLImage(image));
            }
        }
    }
}

impl Texture for GlesTexture {
    fn width(&self) -> u32 {
        self.0.size.w as u32
    }
    fn height(&self) -> u32 {
        self.0.size.h as u32
    }
    fn size(&self) -> Size<i32, BufferCoord> {
        self.0.size
    }
    fn format(&self) -> Option<Fourcc> {
        let fmt = gl_internal_format_to_fourcc(self.0.format?);
        if self.0.has_alpha {
            fmt
        } else {
            fmt.and_then(get_opaque)
        }
    }
}

/// Texture mapping of a GLES2 texture
#[derive(Debug)]
pub struct GlesMapping {
    pub(super) pbo: ffi::types::GLuint,
    pub(super) format: ffi::types::GLenum,
    pub(super) layout: ffi::types::GLenum,
    pub(super) has_alpha: bool,
    pub(super) size: Size<i32, BufferCoord>,
    pub(super) mapping: AtomicPtr<std::ffi::c_void>,
    pub(super) destruction_callback_sender: Sender<CleanupResource>,
}

impl Texture for GlesMapping {
    fn width(&self) -> u32 {
        self.size.w as u32
    }
    fn height(&self) -> u32 {
        self.size.h as u32
    }
    fn size(&self) -> Size<i32, BufferCoord> {
        self.size
    }
    fn format(&self) -> Option<Fourcc> {
        let fmt = gl_read_format_to_fourcc(self.format, self.layout);
        if self.has_alpha {
            fmt
        } else {
            fmt.and_then(get_opaque)
        }
    }
}
impl TextureMapping for GlesMapping {
    fn flipped(&self) -> bool {
        true
    }
    fn format(&self) -> Fourcc {
        Texture::format(self).expect("Should never happen")
    }
}

impl Drop for GlesMapping {
    fn drop(&mut self) {
        let _ = self.destruction_callback_sender.send(CleanupResource::Mapping(
            self.pbo,
            self.mapping.load(Ordering::SeqCst),
        ));
    }
}
