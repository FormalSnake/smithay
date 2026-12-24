//! What a frame keeps of a compositor-owned dmabuf. Assigning a plane needs a DRM device.

use super::*;
use crate::backend::allocator::dmabuf::DmabufFlags;

#[derive(Debug)]
struct TestFramebuffer(framebuffer::Handle);

impl AsRef<framebuffer::Handle> for TestFramebuffer {
    fn as_ref(&self) -> &framebuffer::Handle {
        &self.0
    }
}

impl Framebuffer for TestFramebuffer {
    fn format(&self) -> DrmFormat {
        DrmFormat {
            code: DrmFourcc::Argb8888,
            modifier: DrmModifier::Linear,
        }
    }
}

fn dmabuf(flags: DmabufFlags) -> Dmabuf {
    let fd = rustix::fs::memfd_create("cursor", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
    let mut builder = Dmabuf::builder((64, 64), DrmFourcc::Argb8888, DrmModifier::Linear, flags);
    builder.add_plane(fd, 0, 256);
    builder.build().unwrap()
}

fn key(dmabuf: &Dmabuf) -> ElementFramebufferCacheKey {
    ElementFramebufferCacheKey::from_underlying_storage(&UnderlyingStorage::Dmabuf(dmabuf), false).unwrap()
}

fn fb(id: u32) -> CachedDrmFramebuffer<TestFramebuffer> {
    let handle = drm::control::from_u32(id).unwrap();
    CachedDrmFramebuffer::new(DrmFramebuffer::Exporter(TestFramebuffer(handle)))
}

#[test]
fn dmabuf_storage_is_exported() {
    let dmabuf = dmabuf(DmabufFlags::empty());
    let storage = UnderlyingStorage::Dmabuf(&dmabuf);
    let exported = ExportBuffer::<GbmBuffer>::from_underlying_storage(&storage);
    assert!(matches!(exported, Some(ExportBuffer::Dmabuf(d)) if *d == dmabuf));
}

#[test]
fn each_dmabuf_has_its_own_framebuffer() {
    let (first, second) = (dmabuf(DmabufFlags::empty()), dmabuf(DmabufFlags::empty()));
    let mut cache = ElementFramebufferCache::default();
    cache.insert(key(&first), Ok(fb(1)));

    assert!(cache.get(&key(&first.clone())).unwrap().unwrap() == &fb(1));
    assert!(cache.get(&key(&second)).is_none());

    cache.insert(key(&second), Ok(fb(2)));
    assert!(cache.get(&key(&first)).unwrap().unwrap() == &fb(1));
    assert!(cache.get(&key(&second)).unwrap().unwrap() == &fb(2));
}

#[test]
fn dropped_dmabuf_leaves_the_cache() {
    let (kept, dropped) = (dmabuf(DmabufFlags::empty()), dmabuf(DmabufFlags::empty()));
    let mut cache = ElementFramebufferCache::default();
    cache.insert(key(&kept), Ok(fb(1)));
    cache.insert(key(&dropped), Ok(fb(2)));

    cache.cleanup();
    assert_eq!(cache.fb_cache.len(), 2);
    drop(dropped);
    cache.cleanup();
    assert_eq!(cache.fb_cache.len(), 1);
    assert!(cache.get(&key(&kept)).is_some());
}

#[test]
fn scanout_holds_the_dmabuf_until_it_is_replaced() {
    let dmabuf = dmabuf(DmabufFlags::empty());
    let storage = UnderlyingStorage::Dmabuf(&dmabuf);
    let _key = key(&dmabuf);
    assert!(!dmabuf.is_shared());

    let on_screen = ScanoutBuffer::<GbmBuffer>::from_underlying_storage(storage).unwrap();
    assert!(dmabuf.is_shared());
    drop(on_screen);
    assert!(!dmabuf.is_shared());
}

#[test]
fn y_inverted_dmabuf_is_flipped() {
    for (flags, transform) in [
        (DmabufFlags::empty(), Transform::Normal),
        (DmabufFlags::Y_INVERT, Transform::Flipped),
    ] {
        let dmabuf = dmabuf(flags);
        let storage = UnderlyingStorage::Dmabuf(&dmabuf);
        assert_eq!(
            apply_underlying_storage_transform(Transform::Normal, &storage),
            transform
        );
    }
}

/// A frame with one plane that changed in a way that asks for a test.
fn changed(skip_tests: bool) -> FrameState<GbmBuffer, TestFramebuffer> {
    let state = PlaneState {
        needs_test: true,
        ..Default::default()
    };
    let mut planes = SmallVec::new();
    planes.push((drm::control::from_u32(1).unwrap(), state));
    FrameState { planes, skip_tests }
}

#[test]
fn skip_tests_leaves_nothing_to_test() {
    let previous = changed(false);

    let mut tested = changed(false);
    assert!(!tested.goes_untested(&previous, false));
    assert!(tested.planes[0].1.needs_test);

    let mut untested = changed(true);
    assert!(untested.goes_untested(&previous, false));
    assert!(!untested.planes[0].1.needs_test);
}
