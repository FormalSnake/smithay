//! Elements of a turned or scaled buffer, drawn in part and changed in part.
//!
//! What the whole buffer looks like when it is drawn is the measure, so these tests don't repeat how a transform is
//! defined.

use super::{
    Element, Id, Kind, RenderElement,
    memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
    texture::TextureRenderElement,
    utils::CropRenderElement,
};
use crate::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Bind, Color32F, ExportMem, Frame, ImportMem, Offscreen, Renderer,
            gles::{GlesRenderer, GlesTexture, context_activation_tests::test_renderer},
            utils::{CommitCounter, DamageBag},
        },
    },
    utils::{Buffer, Logical, Physical, Point, Rectangle, Scale, Size, Transform},
};

const SURFACE: (i32, i32) = (4, 3);
const TRANSFORMS: [Transform; 8] = [
    Transform::Normal,
    Transform::_90,
    Transform::_180,
    Transform::_270,
    Transform::Flipped,
    Transform::Flipped90,
    Transform::Flipped180,
    Transform::Flipped270,
];

/// A buffer whose surface is [`SURFACE`] in size, with a colour of its own in each pixel of the surface.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Picture {
    pub(crate) transform: Transform,
    pub(crate) scale: i32,
}

impl Picture {
    pub(crate) fn size(&self) -> Size<i32, Buffer> {
        let size = self.transform.transform_size(Size::<i32, Logical>::from(SURFACE));
        size.to_buffer(self.scale, Transform::Normal)
    }

    /// The pixels in Argb8888, with those of `changed` in another colour.
    pub(crate) fn pixels(&self, changed: Option<Rectangle<i32, Buffer>>) -> Vec<u8> {
        let size = self.size();
        let points = (0..size.h).flat_map(|y| (0..size.w).map(move |x| Point::from((x, y))));
        points
            .flat_map(|point: Point<i32, Buffer>| {
                let (red, green) = (point.x / self.scale * 50, point.y / self.scale * 50);
                let blue = if changed.is_some_and(|changed| changed.contains(point)) {
                    250
                } else {
                    20
                };
                [blue, green as u8, red as u8, 255]
            })
            .collect()
    }

    /// The parts of the buffer that are a pixel of the surface.
    fn parts(&self) -> impl Iterator<Item = Rectangle<i32, Buffer>> + use<> {
        let (size, scale) = (self.size(), self.scale);
        (0..size.h / scale).flat_map(move |y| {
            (0..size.w / scale)
                .map(move |x| Rectangle::new((x * scale, y * scale).into(), (scale, scale).into()))
        })
    }
}

type Drawn = Vec<[u8; 4]>;

/// Draws the element alone, in a target of its size.
fn draw<E>(renderer: &mut GlesRenderer, element: &E, scale: i32) -> (Drawn, Size<i32, Physical>)
where
    E: RenderElement<GlesRenderer>,
{
    let size = element.geometry(Scale::from(f64::from(scale))).size;
    let all = Rectangle::from_size(size);
    let in_buffer = Size::from((size.w, size.h));
    let mut texture: GlesTexture = renderer.create_buffer(Fourcc::Argb8888, in_buffer).unwrap();
    let mut target = renderer.bind(&mut texture).unwrap();
    let mut frame = renderer.render(&mut target, size, Transform::Normal).unwrap();
    frame.clear(Color32F::TRANSPARENT, &[all]).unwrap();
    element
        .draw(&mut frame, element.src(), all, &[all], &[], None)
        .unwrap();
    drop(frame.finish().unwrap());
    let read = Rectangle::from_size(in_buffer);
    let pixels = renderer
        .copy_framebuffer(&target, read, Fourcc::Argb8888)
        .unwrap();
    let pixels = renderer.map_texture(&pixels).unwrap();
    (pixels.as_chunks().0.to_vec(), size)
}

/// The smallest rectangle around all that is different.
fn difference(before: &Drawn, after: &Drawn, size: Size<i32, Physical>) -> Option<Rectangle<i32, Physical>> {
    let changed = before.iter().zip(after).enumerate().filter(|(_, (a, b))| a != b);
    let pixels = changed.map(|(at, _)| {
        let at = at as i32;
        Rectangle::new((at % size.w, at / size.w).into(), (1, 1).into())
    });
    pixels.reduce(|a, b| a.merge(b))
}

/// Checks an element for all transforms, with a buffer scale of one and of two.
///
/// `make` gets the part of the surface to show and the part of the buffer that changed, and returns the element after
/// the change with the commit it had before. With `opaque` the part that changed is also the opaque one.
pub(crate) fn check<E: RenderElement<GlesRenderer>>(
    opaque: bool,
    mut make: impl FnMut(
        &mut GlesRenderer,
        Picture,
        Option<Rectangle<i32, Logical>>,
        Option<Rectangle<i32, Buffer>>,
    ) -> (E, CommitCounter),
) {
    let mut renderer = test_renderer();
    let renderer = &mut renderer;
    let crop = Rectangle::<i32, Logical>::new((2, 0).into(), (2, 1).into());
    for picture in TRANSFORMS
        .into_iter()
        .flat_map(|transform| [1, 2].map(|scale| Picture { transform, scale }))
    {
        let scale = picture.scale;
        let (element, _) = make(renderer, picture, None, None);
        let (whole, size) = draw(renderer, &element, scale);
        assert_eq!(size, Size::from(SURFACE).upscale(scale), "{picture:?}");

        let on_whole = crop.to_physical(scale);
        let (element, _) = make(renderer, picture, Some(crop), None);
        let (part, part_size) = draw(renderer, &element, scale);
        assert_eq!(part_size, on_whole.size, "{picture:?}");
        let expected = (0..size.h).flat_map(|y| (0..size.w).map(move |x| Point::from((x, y))));
        let expected = expected
            .zip(&whole)
            .filter(|(point, _)| on_whole.contains(*point));
        let expected: Drawn = expected.map(|(_, pixel)| *pixel).collect();
        assert_eq!(part, expected, "the part of {picture:?}");

        for (shown, before, size) in [(None, &whole, size), (Some(crop), &part, part_size)] {
            let mut seen = 0;
            for changed in picture.parts() {
                let (element, commit) = make(renderer, picture, shown, Some(changed));
                let (after, _) = draw(renderer, &element, scale);
                let Some(difference) = difference(before, &after, size) else {
                    continue;
                };
                seen += 1;
                let on_output = Scale::from(f64::from(scale));
                let what = format!("{changed:?} of {picture:?}, shown: {shown:?}");
                assert_eq!(
                    element.damage_since(on_output, Some(commit)).to_vec(),
                    [difference],
                    "{what}"
                );
                if opaque {
                    assert_eq!(
                        element.opaque_regions(on_output).to_vec(),
                        [difference],
                        "opaque, {what}"
                    );
                }
            }
            assert_eq!(
                seen,
                size.w * size.h / scale / scale,
                "{picture:?}, shown: {shown:?}"
            );
        }
    }
}

fn memory(
    renderer: &mut GlesRenderer,
    picture: Picture,
    shown: Option<Rectangle<i32, Logical>>,
    changed: Option<Rectangle<i32, Buffer>>,
) -> (MemoryRenderBufferRenderElement<GlesRenderer>, CommitCounter) {
    let Picture { transform, scale } = picture;
    let pixels = picture.pixels(None);
    let opaque = changed.map(|changed| vec![changed]);
    let mut buffer = MemoryRenderBuffer::from_slice(
        &pixels,
        Fourcc::Argb8888,
        picture.size(),
        scale,
        transform,
        opaque,
    );
    let mut element = |buffer: &MemoryRenderBuffer| {
        let (at, shown) = ((0., 0.), shown.map(|shown| shown.to_f64()));
        MemoryRenderBufferRenderElement::from_buffer(
            renderer,
            at,
            buffer,
            None,
            shown,
            None,
            Kind::Unspecified,
        )
        .unwrap()
    };
    let commit = element(&buffer).current_commit();
    if let Some(changed) = changed {
        let draw = |memory: &mut [u8]| {
            memory.copy_from_slice(&picture.pixels(Some(changed)));
            Ok::<_, ()>(vec![changed])
        };
        buffer.render().draw(draw).unwrap();
    }
    (element(&buffer), commit)
}

fn texture(
    renderer: &mut GlesRenderer,
    picture: Picture,
    shown: Option<Rectangle<i32, Logical>>,
    changed: Option<Rectangle<i32, Buffer>>,
) -> (TextureRenderElement<GlesTexture>, CommitCounter) {
    let texture = renderer
        .import_memory(&picture.pixels(changed), Fourcc::Argb8888, picture.size(), false)
        .unwrap();
    let mut damage = DamageBag::default();
    let commit = damage.current_commit();
    damage.add(changed);
    let element = TextureRenderElement::from_texture_with_damage(
        Id::new(),
        renderer.context_id(),
        (0., 0.),
        texture,
        picture.scale,
        picture.transform,
        None,
        shown.map(|shown| shown.to_f64()),
        None,
        changed.map(|changed| vec![changed]),
        damage.snapshot(),
        Kind::Unspecified,
    );
    (element, commit)
}

#[test]
fn memory_elements() {
    check(true, memory);
}

#[test]
fn texture_elements() {
    check(true, texture);
}

#[test]
fn cropped_elements() {
    check(true, |renderer, picture, shown, changed| {
        let (element, commit) = texture(renderer, picture, None, changed);
        let scale = picture.scale;
        let shown = shown.unwrap_or_else(|| Rectangle::from_size(SURFACE.into()));
        let element = CropRenderElement::from_element(element, f64::from(scale), shown.to_physical(scale));
        (element.unwrap(), commit)
    });
}

/// The size an element is drawn at says nothing about which part of the buffer it shows.
#[test]
fn stretched_elements_show_the_same_part() {
    let mut renderer = test_renderer();
    let renderer = &mut renderer;
    let shown = Rectangle::new((2., 0.).into(), (2., 1.).into());
    for transform in TRANSFORMS {
        let picture = Picture { transform, scale: 2 };
        let size = picture.size();
        let pixels = picture.pixels(None);
        let buffer = MemoryRenderBuffer::from_slice(&pixels, Fourcc::Argb8888, size, 2, transform, None);
        let pixels = renderer
            .import_memory(&pixels, Fourcc::Argb8888, size, false)
            .unwrap();
        let mut src = |size: Option<Size<i32, Logical>>| {
            let (at, kind) = ((0., 0.), Kind::Unspecified);
            let memory = MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                at,
                &buffer,
                None,
                Some(shown),
                size,
                kind,
            );
            let context = renderer.context_id();
            let pixels = pixels.clone();
            let texture = TextureRenderElement::from_static_texture(
                Id::new(),
                context,
                at,
                pixels,
                2,
                transform,
                None,
                Some(shown),
                size,
                None,
                kind,
            );
            [memory.unwrap().src(), texture.src()]
        };
        assert_eq!(src(None), src(Some((7, 5).into())), "{transform:?}");
    }
}
