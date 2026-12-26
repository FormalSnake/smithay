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
        (DmabufFlags::Y_INVERT, Transform::Flipped180),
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

const ALL: [Transform; 8] = [
    Transform::Normal,
    Transform::_90,
    Transform::_180,
    Transform::_270,
    Transform::Flipped,
    Transform::Flipped90,
    Transform::Flipped180,
    Transform::Flipped270,
];

/// A picture as rows of numbers.
type Rows = Vec<Vec<u8>>;

fn picture() -> Rows {
    vec![vec![1, 2, 3], vec![4, 5, 6]]
}

fn mirrored(rows: &Rows) -> Rows {
    rows.iter()
        .map(|row| row.iter().rev().copied().collect())
        .collect()
}

fn upside_down(rows: &Rows) -> Rows {
    rows.iter().rev().cloned().collect()
}

/// By a quarter counter clockwise: the last column becomes the first row.
fn quarter(rows: &Rows) -> Rows {
    let columns = (0..rows[0].len()).rev();
    columns
        .map(|column| rows.iter().map(|row| row[column]).collect())
        .collect()
}

/// As the protocol has it: mirrored from left to right first, and then turned counter clockwise.
fn turned(transform: Transform, rows: &Rows) -> Rows {
    let start = if transform.flipped() {
        mirrored(rows)
    } else {
        rows.clone()
    };
    (0..transform.degrees() / 90).fold(start, |rows, _| quarter(&rows))
}

/// What a plane shows of a buffer, by the kernel's words for its bits.
fn on_plane(transform: Transform, rows: &Rows) -> Rows {
    let bits = crate::backend::drm::surface::atomic::rotation_bits(transform);
    let (turns, reflect_x, reflect_y) = (bits & 0b1111, bits & 0b1_0000 != 0, bits & 0b10_0000 != 0);
    assert!(turns.is_power_of_two(), "the kernel refuses {bits:#b}");
    let start = if reflect_x { mirrored(rows) } else { rows.clone() };
    let start = if reflect_y { upside_down(&start) } else { start };
    (0..turns.trailing_zeros()).fold(start, |rows, _| quarter(&rows))
}

#[test]
fn a_plane_shows_a_turned_buffer_as_the_output_is_turned() {
    for buffer in ALL {
        for output in ALL {
            let shown = on_plane(
                apply_output_transform(buffer, output),
                &turned(buffer, &picture()),
            );
            assert_eq!(shown, turned(output, &picture()), "{buffer:?} on {output:?}");
        }
    }
}

#[test]
fn a_plane_shows_a_buffer_that_is_upside_down_the_right_way_round() {
    let dmabuf = dmabuf(DmabufFlags::Y_INVERT);
    for buffer in ALL {
        let storage = UnderlyingStorage::Dmabuf(&dmabuf);
        let transform = apply_underlying_storage_transform(buffer, &storage);
        let shown = on_plane(
            apply_output_transform(transform, Transform::Normal),
            &upside_down(&turned(buffer, &picture())),
        );
        assert_eq!(shown, picture(), "{buffer:?}");
    }
}

#[test]
fn the_pointer_is_turned_and_where_it_would_be_drawn() {
    let (width, height) = (9, 7);
    let (location, plane) = (Point::from((4, 3)), Size::<i32, Physical>::from((6, 4)));
    for output in ALL {
        let mut on_output = vec![vec![0; width]; height];
        for (y, row) in picture().iter().enumerate() {
            on_output[3 + y][4..7].copy_from_slice(row);
        }
        let render = output.invert();
        let mut buffer = [0; 24];
        let source = picture().concat();
        assert!(copy_turned(
            (&source, 3),
            (3, 2).into(),
            (&mut buffer, 6),
            plane,
            1,
            render
        ));
        let too_large = plane.w.max(plane.h) + 1;
        for size in [(too_large, 1), (1, too_large)] {
            let source = [0; 64];
            assert!(!copy_turned(
                (&source, 8),
                size.into(),
                (&mut buffer, 6),
                plane,
                1,
                render
            ));
        }
        let size = Size::from((width as i32, height as i32));
        let at = cursor_plane_location(location, plane, render, size);
        let whole = turned(output, &on_output);
        let mut shown = vec![vec![0; whole[0].len()]; whole.len()];
        for (i, pixel) in buffer.iter().enumerate().filter(|(_, pixel)| **pixel != 0) {
            let (x, y) = (at.x + i as i32 % 6, at.y + i as i32 / 6);
            shown[y as usize][x as usize] = *pixel;
        }
        assert_eq!(shown, whole, "{output:?}");
    }
}
