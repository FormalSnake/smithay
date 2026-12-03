//! Helper for effective output damage tracking
//!
//! # Why use this implementation
//!
//! The [`OutputDamageTracker`] in combination with the [`RenderElement`] trait
//! can help you to reduce resource consumption by tracking what elements have
//! been damaged and only redraw the damaged parts on an output.
//!
//! It does so by keeping track of the last used [`CommitCounter`] for all provided
//! [`RenderElement`]s and queries the element for new damage on each call to [`render_output`](OutputDamageTracker::render_output) or [`damage_output`](OutputDamageTracker::damage_output).
//!
//! Additionally the damage tracker will automatically generate damage in the following situations:
//! - Current geometry for elements entering the output
//! - Current and last known geometry for moved elements (includes z-index changes)
//! - Last known geometry for elements no longer present
//!
//! Elements fully occluded by opaque regions as defined by elements higher in the stack are skipped.
//! The actual action taken by the damage tracker can be inspected from the returned [`RenderElementStates`].
//!
//! You can initialize it with a static output by using [`OutputDamageTracker::new`] or
//! allow it to track a specific [`Output`] with [`OutputDamageTracker::from_output`].
//!
//! See the [`renderer::element`](crate::backend::renderer::element) module for more information
//! about how to use [`RenderElement`].
//!
//! # How to use it
//!
//! ```no_run
//! # use smithay::{
//! #     backend::renderer::{Color32F, DebugFlags, Frame, ImportMem, Renderer, Texture, TextureFilter, sync::SyncPoint, test::{DummyRenderer, DummyFramebuffer}},
//! #     utils::{Buffer, Physical, Rectangle, Size},
//! # };
//! use smithay::{
//!     backend::{
//!         allocator::Fourcc,
//!         renderer::{
//!             damage::OutputDamageTracker,
//!             element::{
//!                 Kind,
//!                 memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
//!             }
//!         },
//!     },
//!     utils::{Point, Transform},
//! };
//! use std::time::{Duration, Instant};
//!
//! const WIDTH: i32 = 10;
//! const HEIGHT: i32 = 10;
//! # let mut renderer = DummyRenderer::default();
//! # let mut framebuffer = DummyFramebuffer;
//! # let buffer_age = 0;
//!
//! // Initialize a new damage tracker for a static output
//! let mut damage_tracker = OutputDamageTracker::new((800, 600), 1.0, Transform::Normal);
//!
//! // Initialize a buffer to render
//! let mut memory_buffer = MemoryRenderBuffer::new(Fourcc::Argb8888, (WIDTH, HEIGHT), 1, Transform::Normal, None);
//!
//! let mut last_update = Instant::now();
//!
//! loop {
//!     let now = Instant::now();
//!     if now.duration_since(last_update) >= Duration::from_secs(3) {
//!         let mut render_context = memory_buffer.render();
//!
//!         render_context.draw(|_buffer| {
//!             // Update the changed parts of the buffer
//!
//!             // Return the updated parts
//!             Result::<_, ()>::Ok(vec![Rectangle::from_size((WIDTH, HEIGHT).into())])
//!         });
//!
//!         last_update = now;
//!     }
//!
//!     // Create a render element from the buffer
//!     let location = Point::from((100.0, 100.0));
//!     let render_element =
//!         MemoryRenderBufferRenderElement::from_buffer(&mut renderer, location, &memory_buffer, None, None, None, Kind::Unspecified)
//!         .expect("Failed to upload memory to gpu");
//!
//!     // Render the output
//!     damage_tracker
//!         .render_output(
//!             &mut renderer,
//!             &mut framebuffer,
//!             buffer_age,
//!             &[render_element],
//!             [0.8, 0.8, 0.9, 1.0],
//!         )
//!         .expect("failed to render the output");
//! }
//! ```

use std::{
    collections::{HashMap, HashSet, VecDeque},
    ops::Range,
    sync::Once,
};

use indexmap::IndexMap;
use smallvec::{SmallVec, smallvec};
use tracing::{info_span, instrument, trace, warn};

use crate::{
    backend::renderer::{Frame, element::RenderElementPresentationState},
    output::{Output, OutputModeSource, OutputNoMode},
    utils::{Buffer as BufferCoords, Physical, Rectangle, Scale, Size, Transform, user_data::UserDataMap},
};

use super::{
    Color32F,
    element::{Element, Id, RenderElement, RenderElementState, RenderElementStates},
    sync::SyncPoint,
    utils::CommitCounter,
};

use super::{Renderer, Texture};

mod shaper;

use shaper::DamageShaper;

const MAX_AGE: usize = 4;

#[derive(Debug, Clone, Copy)]
struct ElementInstanceState {
    last_src: Rectangle<f64, BufferCoords>,
    last_geometry: Rectangle<i32, Physical>,
    last_transform: Transform,
    last_alpha: f32,
    last_z_index: usize,
    /// The instance's position among the instances of elements the current
    /// frame has too, set at the start of each damage pass.
    last_shared_rank: usize,
    last_is_framebuffer_effect: bool,
}

impl ElementInstanceState {
    #[inline]
    fn matches(
        &self,
        src: Rectangle<f64, BufferCoords>,
        geometry: Rectangle<i32, Physical>,
        transform: Transform,
        alpha: f32,
        shared_rank: Option<usize>,
        is_framebuffer_effect: bool,
    ) -> bool {
        self.last_src == src
            && self.last_geometry == geometry
            && self.last_transform == transform
            && self.last_alpha == alpha
            && Some(self.last_shared_rank) == shared_rank
            && self.last_is_framebuffer_effect == is_framebuffer_effect
    }
}

#[derive(Debug, Clone)]
struct ElementState {
    last_commit: CommitCounter,
    last_instances: SmallVec<[ElementInstanceState; 1]>,
}

impl ElementState {
    #[inline]
    fn instance_matches(
        &self,
        src: Rectangle<f64, BufferCoords>,
        geometry: Rectangle<i32, Physical>,
        transform: Transform,
        alpha: f32,
        shared_rank: Option<usize>,
        is_framebuffer_effect: bool,
    ) -> bool {
        self.last_instances.iter().any(|instance| {
            instance.matches(
                src,
                geometry,
                transform,
                alpha,
                shared_rank,
                is_framebuffer_effect,
            )
        })
    }
}

#[derive(Debug, Default)]
struct RendererState {
    transform: Option<Transform>,
    size: Option<Size<i32, Physical>>,
    elements: IndexMap<Id, ElementState>,
    effects_cache: HashMap<Id, UserDataMap>,
    old_damage: VecDeque<Vec<Rectangle<i32, Physical>>>,
    opaque_regions: Vec<Rectangle<i32, Physical>>,
    clear_color: Option<Color32F>,
}

/// Damage tracker for a single output
#[derive(Debug)]
pub struct OutputDamageTracker {
    mode: OutputModeSource,
    last_state: RendererState,
    damage_shaper: DamageShaper,
    damage: Vec<Rectangle<i32, Physical>>,
    element_damage: Vec<Rectangle<i32, Physical>>,
    opaque_regions: Vec<Rectangle<i32, Physical>>,
    opaque_regions_index: Vec<Range<usize>>,
    element_damage_index: Vec<usize>,
    element_opaque_regions: Vec<Rectangle<i32, Physical>>,
    element_visible_area_workhouse: Vec<Rectangle<i32, Physical>>,
    shared_rank_workhouse: Vec<Option<usize>>,
    span: tracing::Span,
}

/// Errors thrown by [`OutputDamageTracker::render_output`]
#[derive(thiserror::Error)]
pub enum Error<E: std::error::Error> {
    /// The provided [`Renderer`] returned an error
    #[error(transparent)]
    Rendering(E),
    /// The given [`Output`] has no mode set
    #[error(transparent)]
    OutputNoMode(#[from] OutputNoMode),
}

/// Represents the result from rendering the output
#[derive(Debug)]
pub struct RenderOutputResult<'a> {
    /// Holds the sync point of the rendering operation
    pub sync: SyncPoint,
    /// Holds the damage from the rendering operation
    pub damage: Option<&'a Vec<Rectangle<i32, Physical>>>,
    /// Holds the render element states
    pub states: RenderElementStates,
}

impl RenderOutputResult<'_> {
    fn skipped(states: RenderElementStates) -> Self {
        Self {
            sync: SyncPoint::signaled(),
            damage: None,
            states,
        }
    }
}

impl<E: std::error::Error> std::fmt::Debug for Error<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Rendering(err) => std::fmt::Debug::fmt(err, f),
            Error::OutputNoMode(err) => std::fmt::Debug::fmt(err, f),
        }
    }
}

impl OutputDamageTracker {
    /// Initialize a static [`OutputDamageTracker`]
    pub fn new(
        size: impl Into<Size<i32, Physical>>,
        scale: impl Into<Scale<f64>>,
        transform: Transform,
    ) -> Self {
        Self {
            mode: OutputModeSource::Static {
                size: size.into(),
                scale: scale.into(),
                transform,
            },
            last_state: Default::default(),
            damage_shaper: Default::default(),
            damage: Default::default(),
            element_damage: Default::default(),
            opaque_regions: Default::default(),
            opaque_regions_index: Default::default(),
            element_damage_index: Default::default(),
            element_opaque_regions: Default::default(),
            element_visible_area_workhouse: Default::default(),
            shared_rank_workhouse: Default::default(),
            span: info_span!("renderer_damage"),
        }
    }

    /// Initialize a new [`OutputDamageTracker`] from an [`Output`]
    ///
    /// The renderer will keep track of changes to the [`Output`]
    /// and handle size and scaling changes automatically on the
    /// next call to [`render_output`](OutputDamageTracker::render_output)
    pub fn from_output(output: &Output) -> Self {
        Self {
            mode: OutputModeSource::Auto(output.downgrade()),
            damage_shaper: Default::default(),
            damage: Default::default(),
            element_damage: Default::default(),
            opaque_regions: Default::default(),
            opaque_regions_index: Default::default(),
            element_damage_index: Default::default(),
            element_opaque_regions: Default::default(),
            element_visible_area_workhouse: Default::default(),
            shared_rank_workhouse: Default::default(),
            last_state: Default::default(),
            span: info_span!("renderer_damage", output = output.name()),
        }
    }

    /// Initialize a new [`OutputDamageTracker`] from an [`OutputModeSource`].
    ///
    /// This should only be used when trying to support both static and automatic output mode
    /// sources. For known modes use [`OutputDamageTracker::new`] or
    /// [`OutputDamageTracker::from_output`] instead.
    pub fn from_mode_source(output_mode_source: impl Into<OutputModeSource>) -> Self {
        Self {
            mode: output_mode_source.into(),
            span: info_span!("render_damage"),
            damage_shaper: Default::default(),
            damage: Default::default(),
            element_damage: Default::default(),
            element_opaque_regions: Default::default(),
            opaque_regions: Default::default(),
            opaque_regions_index: Default::default(),
            element_damage_index: Default::default(),
            element_visible_area_workhouse: Default::default(),
            shared_rank_workhouse: Default::default(),
            last_state: Default::default(),
        }
    }

    /// Get the [`OutputModeSource`] of the [`OutputDamageTracker`]
    pub fn mode(&self) -> &OutputModeSource {
        &self.mode
    }

    /// Render this output with the provided [`Renderer`]
    ///
    /// - `elements` for this output in front-to-back order
    #[instrument(level = "trace", parent = &self.span, skip(renderer, framebuffer, elements, clear_color))]
    #[profiling::function]
    pub fn render_output<E, R>(
        &mut self,
        renderer: &mut R,
        framebuffer: &mut R::Framebuffer<'_>,
        age: usize,
        elements: &[E],
        clear_color: impl Into<Color32F>,
    ) -> Result<RenderOutputResult<'_>, Error<R::Error>>
    where
        E: RenderElement<R>,
        R: Renderer,
        R::TextureId: Texture,
    {
        let clear_color = clear_color.into();
        let (output_size, output_scale, output_transform) =
            std::convert::TryInto::<(Size<i32, Physical>, Scale<f64>, Transform)>::try_into(&self.mode)?;

        // Output transform is specified in surface-rotation, so inversion gives us the
        // render transform for the output itself.
        let output_transform = output_transform.invert();

        // We have to apply to output transform to the output size so that the intersection
        // tests in damage_output_internal produces the correct results and do not crop
        // damage with the wrong size
        let output_geo = Rectangle::from_size(output_transform.transform_size(output_size));

        // This will hold all the damage we need for this rendering step
        let mut render_elements: Vec<&E> = Vec::with_capacity(elements.len());
        let states = self.damage_output_internal(
            age,
            elements,
            output_scale,
            output_transform,
            output_geo,
            Some(clear_color),
            &mut render_elements,
            None,
        );

        if self.damage.is_empty() {
            trace!("no damage, skipping rendering");
            return Ok(RenderOutputResult::skipped(states));
        }

        self.render_output_internal(renderer, framebuffer, &render_elements, clear_color, states)
    }

    /// Render this output with the provided [`Renderer`] and provided states.
    ///
    /// Note: This is meant for cases, where rendering should happen with a different
    /// age value, but `damage_output` was used previously to reflect some internal
    /// damage tracking.
    ///
    /// - `elements` for this output in front-to-back order
    #[instrument(level = "trace", parent = &self.span, skip(renderer, framebuffer, elements, clear_color, states))]
    #[profiling::function]
    pub fn render_output_with_states<E, R>(
        &mut self,
        renderer: &mut R,
        framebuffer: &mut R::Framebuffer<'_>,
        age: usize,
        elements: &[E],
        clear_color: impl Into<Color32F>,
        states: RenderElementStates,
    ) -> Result<RenderOutputResult<'_>, Error<R::Error>>
    where
        E: RenderElement<R>,
        R: Renderer,
        R::TextureId: Texture,
    {
        let clear_color = clear_color.into();
        let (output_size, output_scale, output_transform) =
            std::convert::TryInto::<(Size<i32, Physical>, Scale<f64>, Transform)>::try_into(&self.mode)?;

        // Output transform is specified in surface-rotation, so inversion gives us the
        // render transform for the output itself.
        let output_transform = output_transform.invert();

        // We have to apply to output transform to the output size so that the intersection
        // tests in damage_output_internal produces the correct results and do not crop
        // damage with the wrong size
        let output_geo = Rectangle::from_size(output_transform.transform_size(output_size));

        // This will hold all the damage we need for this rendering step
        let mut render_elements: Vec<&E> = Vec::with_capacity(elements.len());
        let _ = self.damage_output_internal(
            age,
            elements,
            output_scale,
            output_transform,
            output_geo,
            Some(clear_color),
            &mut render_elements,
            Some(&states),
        );

        if self.damage.is_empty() {
            trace!("no damage, skipping rendering");
            return Ok(RenderOutputResult::skipped(states));
        }

        self.render_output_internal(renderer, framebuffer, &render_elements, clear_color, states)
    }

    /// Damage this output and return the damage without actually rendering the difference
    ///
    /// - `elements` for this output in front-to-back order
    #[instrument(level = "trace", parent = &self.span, skip(elements))]
    #[profiling::function]
    pub fn damage_output<'a, 'e, E>(
        &'a mut self,
        age: usize,
        elements: &'e [E],
    ) -> Result<(Option<&'a Vec<Rectangle<i32, Physical>>>, RenderElementStates), OutputNoMode>
    where
        E: Element,
    {
        let (output_size, output_scale, output_transform) = self.mode.clone().try_into()?;

        // Output transform is specified in surface-rotation, so inversion gives us the
        // render transform for the output itself.
        let output_transform = output_transform.invert();

        // We have to apply to output transform to the output size so that the intersection
        // tests in damage_output_internal produces the correct results and do not crop
        // damage with the wrong size
        let output_geo = Rectangle::from_size(output_transform.transform_size(output_size));

        let mut render_elements: Vec<&E> = Vec::with_capacity(elements.len());
        let states = self.damage_output_internal(
            age,
            elements,
            output_scale,
            output_transform,
            output_geo,
            self.last_state.clear_color,
            &mut render_elements,
            None,
        );

        if self.damage.is_empty() {
            Ok((None, states))
        } else {
            Ok((Some(&self.damage), states))
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[profiling::function]
    fn damage_output_internal<'a, E>(
        &mut self,
        age: usize,
        elements: &'a [E],
        output_scale: Scale<f64>,
        output_transform: Transform,
        output_geo: Rectangle<i32, Physical>,
        clear_color: Option<Color32F>,
        render_elements: &mut Vec<&'a E>,
        with_states: Option<&RenderElementStates>,
    ) -> RenderElementStates
    where
        E: Element,
    {
        self.damage.clear();
        self.opaque_regions.clear();
        self.opaque_regions_index.clear();
        self.element_damage_index.clear();

        let mut element_render_states = RenderElementStates {
            states: HashMap::with_capacity(elements.len()),
        };

        // we have to take the element damage to be able to move it around
        let mut element_damage = std::mem::take(&mut self.element_damage);

        let mut element_visible_area_workhouse = std::mem::take(&mut self.element_visible_area_workhouse);

        // An element is redrawn when it moved in the stacking order, but only
        // relative to the elements both frames have: one appearing or going away
        // above it does not change how it looks. So compare each element's rank
        // among those instead of its z-index.
        let mut shared_ranks = std::mem::take(&mut self.shared_rank_workhouse);
        shared_ranks.clear();
        let mut shared_rank = 0;
        shared_ranks.extend(elements.iter().map(|element| {
            self.last_state.elements.contains_key(element.id()).then(|| {
                shared_rank += 1;
                shared_rank - 1
            })
        }));
        {
            let current_ids = elements.iter().map(|e| e.id()).collect::<HashSet<_>>();
            let mut last_instances = self
                .last_state
                .elements
                .iter_mut()
                .filter(|(id, _)| current_ids.contains(id))
                .flat_map(|(_, state)| state.last_instances.iter_mut())
                .collect::<Vec<_>>();
            last_instances.sort_unstable_by_key(|instance| instance.last_z_index);
            for (rank, instance) in last_instances.into_iter().enumerate() {
                instance.last_shared_rank = rank;
            }
        }

        for (element_index, element) in elements.iter().enumerate() {
            let element_id = element.id();
            let element_loc = element.geometry(output_scale).loc;

            // First test if the element overlaps with the output
            // if not we can skip it
            let element_output_geometry = match element.geometry(output_scale).intersection(output_geo) {
                Some(geo) => geo,
                None => continue,
            };

            // Then test if the element is completely hidden behind opaque regions
            element_visible_area_workhouse.clear();
            element_visible_area_workhouse.push(element_output_geometry);
            element_visible_area_workhouse = Rectangle::subtract_rects_many_in_place(
                element_visible_area_workhouse,
                self.opaque_regions.iter().copied(),
            );
            let element_visible_area = element_visible_area_workhouse
                .iter()
                .fold(0usize, |acc, item| acc + (item.size.w * item.size.h) as usize);

            // No need to draw a completely hidden element
            if element_visible_area == 0 {
                // We allow multiple instance of a single element, so do not
                // override the state if we already have one
                if !element_render_states.states.contains_key(element_id) {
                    element_render_states
                        .states
                        .insert(element_id.clone(), RenderElementState::skipped());
                }
                continue;
            }

            let element_src = element.src();
            let element_geometry = element.geometry(output_scale);
            let element_transform = element.transform();
            let element_alpha = element.alpha();
            let element_last_state = self.last_state.elements.get(element.id());
            let element_is_framebuffer_effect = element.is_framebuffer_effect();

            self.element_damage_index.push(self.damage.len());
            if element_last_state
                .map(|s| {
                    !s.instance_matches(
                        element_src,
                        element_geometry,
                        element_transform,
                        element_alpha,
                        shared_ranks[element_index],
                        element_is_framebuffer_effect,
                    )
                })
                .unwrap_or(true)
            {
                if let Some(intersection) = element_geometry.intersection(output_geo) {
                    self.damage.push(intersection);
                }
                if let Some(state) = element_last_state {
                    self.damage.extend(
                        state
                            .last_instances
                            .iter()
                            .filter_map(|i| i.last_geometry.intersection(output_geo)),
                    );
                }
            } else {
                let element_output_damage = element
                    .damage_since(
                        output_scale,
                        self.last_state.elements.get(element_id).map(|s| s.last_commit),
                    )
                    .into_iter()
                    .map(|mut d| {
                        d.loc += element_loc;
                        d
                    })
                    .filter_map(|geo| geo.intersection(output_geo));
                self.damage.extend(element_output_damage);
            }

            let element_opaque_regions_start_index = self.opaque_regions.len();
            let element_opaque_regions = element
                .opaque_regions(output_scale)
                .into_iter()
                .map(|mut region| {
                    region.loc += element_loc;
                    region
                })
                .filter_map(|geo| geo.intersection(output_geo));
            self.opaque_regions.extend(element_opaque_regions);
            let element_opaque_regions_end_index = self.opaque_regions.len();
            self.opaque_regions_index
                .push(element_opaque_regions_start_index..element_opaque_regions_end_index);

            render_elements.push(element);

            if let Some(state) = element_render_states.states.get_mut(element_id) {
                if matches!(state.presentation_state, RenderElementPresentationState::Skipped) {
                    *state = RenderElementState::rendered(element_visible_area);
                } else {
                    state.visible_area += element_visible_area;
                }
                if element_is_framebuffer_effect {
                    // if we have multiple instance of the same Id, we need to force a call
                    // to `capture_framebuffer` before both `draw`-calls, as we can't rely on the cache.
                    static WARN_ONCE: Once = Once::new();
                    WARN_ONCE.call_once(|| {
                        warn!("Duplicated FramebufferEffect element. Re-capturing every frame");
                    });
                    state.needs_capture = true;
                }
            } else {
                element_render_states.states.insert(
                    element_id.clone(),
                    RenderElementState::rendered(element_visible_area),
                );
            }
        }
        std::mem::swap(
            &mut self.element_visible_area_workhouse,
            &mut element_visible_area_workhouse,
        );
        self.shared_rank_workhouse = shared_ranks;

        let mut force_effect_redraw = false;

        // add the damage for elements gone that are not covered an opaque region
        let mut elements_gone = self
            .last_state
            .elements
            .iter()
            .filter(|(id, state)| {
                element_render_states
                    .states
                    .get(id)
                    .map(|state| state.presentation_state == RenderElementPresentationState::Skipped)
                    .unwrap_or(true)
                    // An element drawn fully transparent left nothing on screen,
                    // so nothing needs redrawing now that it is gone. Elements
                    // that only add damage are drawn that way, and are replaced
                    // every frame.
                    && state.last_instances.iter().any(|i| i.last_alpha > 0.0)
            })
            .peekable();

        if elements_gone.peek().is_some() {
            force_effect_redraw = true;
        }

        for (_, state) in elements_gone {
            self.damage.extend(
                state
                    .last_instances
                    .iter()
                    .filter_map(|i| i.last_geometry.intersection(output_geo)),
            );
        }

        // damage regions no longer covered by opaque regions
        element_damage.clear();
        element_damage.extend_from_slice(&self.last_state.opaque_regions);
        element_damage =
            Rectangle::subtract_rects_many_in_place(element_damage, self.opaque_regions.iter().copied());
        if !element_damage.is_empty() {
            force_effect_redraw = true;
        }
        self.damage.extend_from_slice(&element_damage);

        // we no longer need the element damage, return it so that we can
        // re-use its allocation next time
        std::mem::swap(&mut self.element_damage, &mut element_damage);

        if self.last_state.size != Some(output_geo.size)
            || self.last_state.transform != Some(output_transform)
            || self.last_state.clear_color != clear_color
        {
            // The output geometry or transform changed, so just damage everything
            trace!(
                previous_geometry = ?self.last_state.size,
                current_geometry = ?output_geo.size,
                previous_transform = ?self.last_state.transform,
                current_transform = ?output_transform,
                previous_clear_color = ?self.last_state.clear_color,
                current_clear_color = ?clear_color,
                "Output geometry, transform or clear color changed, damaging whole output geometry");
            self.damage.clear();
            self.damage.push(output_geo);
            force_effect_redraw = true;
        }

        // for backdrop elements check if anything below them changed and add full-damage, if it did.
        //
        // Go from the bottom up. A re-capture changes what an effect draws, so
        // the effects above it have to see the damage it adds. The effects below
        // it must not: they read only what is under them, which has not changed,
        // and their cached captures stay valid for redrawing the region.
        for (z_index, element) in render_elements
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, e)| e.is_framebuffer_effect())
        {
            let damage_index = if force_effect_redraw {
                0
            } else {
                self.element_damage_index[z_index]
            };
            let opaque_regions_index = if force_effect_redraw {
                self.opaque_regions.len()
            } else {
                self.opaque_regions_index[z_index].start
            };
            // The capture samples the whole capture region (geometry plus any
            // padding the effect needs, e.g. blur kernel reach). Everything
            // the capture reads must be redrawn below this element for the
            // current frame — otherwise the sampled framebuffer still holds
            // an older frame's final composite (including this element itself
            // and anything above it) outside the damaged area, which shows up
            // as flicker or clear-color bleed in the effect output.
            let capture_region = element.framebuffer_capture_region(output_scale);
            // SAFETY: render_elements only contains elements overlapping with the output
            // geometry and the capture region always contains the geometry.
            let capture_intersection = capture_region.intersection(output_geo).unwrap();
            let element_state = element_render_states.states.get_mut(element.id()).unwrap();
            let with_element_state = with_states
                .as_ref()
                .and_then(|states| states.states.get(element.id()));

            if element_state.needs_capture
                || with_element_state.is_some_and(|state| state.needs_capture)
                || self
                    .damage
                    .iter()
                    .skip(damage_index)
                    .any(|d| d.overlaps(capture_intersection))
            {
                element_state.needs_capture = true;
                self.damage.push(capture_intersection);
                // also drop all opaque regions on top, so they don't block re-drawing below the blur element
                for region in self.opaque_regions.iter_mut().take(opaque_regions_index) {
                    // we want to leave `self.opaque_regions_index` intact,
                    // fixing it up would be very involved, so lets do the next best thing
                    // and keep at least part of the opaque region, if possible.
                    *region = Rectangle::subtract_rect(*region, capture_intersection)
                        .into_iter()
                        .next()
                        .unwrap_or_default();
                }
            }
        }

        // That is all completely new damage, which we need to store for subsequent renders
        let mut new_damage = self.damage.clone();
        new_damage.shrink_to_fit();

        // We now add old damage states, if we have an age value
        if age > 0 && self.last_state.old_damage.len() >= age {
            trace!("age of {} recent enough, using old damage", age);
            // We do not need even older states anymore
            self.last_state.old_damage.truncate(age);
            self.damage
                .extend(self.last_state.old_damage.iter().take(age - 1).flatten().copied());
        } else {
            trace!(
                "no old damage available, re-render everything. age: {} old_damage len: {}",
                age,
                self.last_state.old_damage.len(),
            );
            // we still truncate the old damage to prevent growing
            // indefinitely in case we are continuously called with
            // an age of 0
            self.last_state.old_damage.truncate(MAX_AGE);
            // just damage everything, if we have no damage
            self.damage.clear();
            self.damage.push(output_geo);
        };

        // Optimize the damage for rendering

        // Clamp all rectangles to the bounds removing the ones without intersection.
        self.damage.retain_mut(|rect| {
            if let Some(intersected) = rect.intersection(output_geo) {
                *rect = intersected;
                true
            } else {
                false
            }
        });

        self.damage_shaper.shape_damage(&mut self.damage);

        if self.damage.is_empty() {
            trace!("nothing damaged, exiting early");
            return element_render_states;
        }

        let mut new_elements_state = std::mem::take(&mut self.last_state.elements);
        new_elements_state.clear();
        new_elements_state.reserve(render_elements.len());
        let new_elements_state =
            render_elements
                .iter()
                .enumerate()
                .fold(new_elements_state, |mut map, (z_index, elem)| {
                    let id = elem.id();
                    let elem_src = elem.src();
                    let elem_alpha = elem.alpha();
                    let elem_geometry = elem.geometry(output_scale);
                    let elem_transform = elem.transform();
                    let element_is_framebuffer_effect = elem.is_framebuffer_effect();

                    if let Some(state) = map.get_mut(id) {
                        state.last_instances.push(ElementInstanceState {
                            last_src: elem_src,
                            last_geometry: elem_geometry,
                            last_transform: elem_transform,
                            last_alpha: elem_alpha,
                            last_z_index: z_index,
                            last_shared_rank: 0,
                            last_is_framebuffer_effect: element_is_framebuffer_effect,
                        });
                    } else {
                        let current_commit = elem.current_commit();
                        map.insert(
                            id.clone(),
                            ElementState {
                                last_commit: current_commit,
                                last_instances: smallvec![ElementInstanceState {
                                    last_src: elem_src,
                                    last_geometry: elem_geometry,
                                    last_transform: elem_transform,
                                    last_alpha: elem_alpha,
                                    last_z_index: z_index,
                                    last_shared_rank: 0,
                                    last_is_framebuffer_effect: element_is_framebuffer_effect,
                                }],
                            },
                        );
                    }

                    map
                });

        self.last_state
            .effects_cache
            .retain(|id, _| new_elements_state.contains_key(id));
        self.last_state.size = Some(output_geo.size);
        self.last_state.transform = Some(output_transform);
        self.last_state.elements = new_elements_state;
        self.last_state.old_damage.push_front(new_damage);
        self.last_state.opaque_regions.clear();
        self.last_state
            .opaque_regions
            .extend(self.opaque_regions.iter().copied());
        self.last_state.opaque_regions.shrink_to_fit();
        self.last_state.clear_color = clear_color;

        element_render_states
    }

    #[instrument(level = "trace", parent = &self.span, skip(renderer, framebuffer, render_elements, clear_color, states))]
    #[profiling::function]
    fn render_output_internal<E, R>(
        &mut self,
        renderer: &mut R,
        framebuffer: &mut R::Framebuffer<'_>,
        render_elements: &[E],
        clear_color: Color32F,
        states: RenderElementStates,
    ) -> Result<RenderOutputResult<'_>, Error<R::Error>>
    where
        E: RenderElement<R>,
        R: Renderer,
        R::TextureId: Texture,
    {
        let (output_size, output_scale, output_transform) =
            std::convert::TryInto::<(Size<i32, Physical>, Scale<f64>, Transform)>::try_into(&self.mode)?;
        // Output transform is specified in surface-rotation, so inversion gives us the
        // render transform for the output itself.
        let output_transform = output_transform.invert();

        trace!(
            "rendering with damage {:?} and opaque regions {:?}",
            self.damage, self.opaque_regions
        );

        let render_res = (|| {
            // we have to take the element damage to be able to move it around
            let mut element_damage = std::mem::take(&mut self.element_damage);
            let mut element_opaque_regions = std::mem::take(&mut self.element_opaque_regions);
            let mut frame = renderer.render(framebuffer, output_size, output_transform)?;

            element_damage.clear();
            element_damage.extend_from_slice(&self.damage);
            element_damage =
                Rectangle::subtract_rects_many_in_place(element_damage, self.opaque_regions.iter().copied());

            trace!("clearing damage {:?}", element_damage);
            frame.clear(clear_color, &element_damage)?;

            for (z_index, element) in render_elements.iter().rev().enumerate() {
                let element_id = element.id();
                let element_geometry = element.geometry(output_scale);

                element_damage.clear();
                element_damage.extend(
                    self.damage
                        .iter()
                        .filter_map(|d| d.intersection(element_geometry)),
                );

                let element_opaque_regions_range =
                    self.opaque_regions_index.iter().rev().nth(z_index).unwrap();
                element_damage = Rectangle::subtract_rects_many_in_place(
                    element_damage,
                    self.opaque_regions[..element_opaque_regions_range.start]
                        .iter()
                        .copied(),
                );
                element_damage.iter_mut().for_each(|d| {
                    d.loc -= element_geometry.loc;
                });

                if element_damage.is_empty() {
                    trace!(
                        "skipping rendering element {:?} with geometry {:?}, no damage",
                        element_id, element_geometry
                    );
                    continue;
                }

                element_opaque_regions.clear();
                element_opaque_regions.extend(
                    self.opaque_regions[element_opaque_regions_range.start..element_opaque_regions_range.end]
                        .iter()
                        .copied()
                        .map(|mut rect| {
                            rect.loc -= element_geometry.loc;
                            rect
                        }),
                );

                trace!(
                    "rendering element {:?} with geometry {:?} and damage {:?}",
                    element_id, element_geometry, element_damage,
                );

                let element_src = element.src();
                if states
                    .element_render_state(element_id.clone())
                    .is_some_and(|state| state.needs_capture)
                {
                    let cache = self
                        .last_state
                        .effects_cache
                        .entry(element_id.clone())
                        .or_default();
                    element.capture_framebuffer(&mut frame, element_src, element_geometry, cache)?;
                }

                element.draw(
                    &mut frame,
                    element_src,
                    element_geometry,
                    &element_damage,
                    &element_opaque_regions,
                    self.last_state.effects_cache.get(element_id),
                )?;
            }

            // return the element damage so that we can re-use the allocation
            std::mem::swap(&mut self.element_damage, &mut element_damage);
            std::mem::swap(&mut self.element_opaque_regions, &mut element_opaque_regions);
            frame.finish()
        })();

        match render_res {
            Ok(sync) => Ok(RenderOutputResult {
                sync,
                damage: Some(&self.damage),
                states,
            }),
            Err(err) => {
                // if the rendering errors on us, we need to be prepared, that this whole buffer was partially updated and thus now unusable.
                // thus clean our old states before returning
                self.last_state = Default::default();
                Err(Error::Rendering(err))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::renderer::element::Id;

    struct TestElement {
        id: Id,
        geometry: Rectangle<i32, Physical>,
        commit: CommitCounter,
        alpha: f32,
        capture_padding: Option<i32>,
    }

    impl TestElement {
        fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
            Self {
                id: Id::new(),
                geometry: Rectangle::new((x, y).into(), (w, h).into()),
                commit: CommitCounter::default(),
                alpha: 1.0,
                capture_padding: None,
            }
        }

        fn transparent(mut self) -> Self {
            self.alpha = 0.0;
            self
        }

        fn effect(mut self, capture_padding: i32) -> Self {
            self.capture_padding = Some(capture_padding);
            self
        }

        fn same(&self) -> Self {
            Self {
                id: self.id.clone(),
                geometry: self.geometry,
                commit: self.commit,
                alpha: self.alpha,
                capture_padding: self.capture_padding,
            }
        }

        fn changed(&self) -> Self {
            let mut element = self.same();
            element.commit.increment();
            element
        }
    }

    impl Element for TestElement {
        fn id(&self) -> &Id {
            &self.id
        }

        fn current_commit(&self) -> CommitCounter {
            self.commit
        }

        fn src(&self) -> Rectangle<f64, BufferCoords> {
            Rectangle::from_size((self.geometry.size.w as f64, self.geometry.size.h as f64).into())
        }

        fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
            self.geometry
        }

        fn alpha(&self) -> f32 {
            self.alpha
        }

        fn is_framebuffer_effect(&self) -> bool {
            self.capture_padding.is_some()
        }

        fn framebuffer_capture_region(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
            let padding = self.capture_padding.unwrap_or(0);
            Rectangle::new(
                (self.geometry.loc.x - padding, self.geometry.loc.y - padding).into(),
                (
                    self.geometry.size.w + 2 * padding,
                    self.geometry.size.h + 2 * padding,
                )
                    .into(),
            )
        }
    }

    fn tracker() -> OutputDamageTracker {
        OutputDamageTracker::new((200, 200), 1.0, Transform::Normal)
    }

    fn frame(
        tracker: &mut OutputDamageTracker,
        elements: &[TestElement],
    ) -> (Vec<Rectangle<i32, Physical>>, RenderElementStates) {
        let (damage, states) = tracker.damage_output(1, elements).unwrap();
        (damage.cloned().unwrap_or_default(), states)
    }

    fn needs_capture(states: &RenderElementStates, element: &TestElement) -> bool {
        states
            .element_render_state(element.id.clone())
            .is_some_and(|state| state.needs_capture)
    }

    #[test]
    fn element_appearing_above_does_not_damage_elements_below() {
        let mut tracker = tracker();
        let window = TestElement::new(0, 0, 100, 100);
        frame(&mut tracker, &[window.same()]);

        let above = TestElement::new(150, 150, 10, 10);
        let (damage, _) = frame(&mut tracker, &[above.same(), window.same()]);
        assert_eq!(damage, vec![above.geometry]);

        let (damage, _) = frame(&mut tracker, &[window.same()]);
        assert_eq!(damage, vec![above.geometry]);
    }

    #[test]
    fn restacking_damages_the_overlap() {
        let mut tracker = tracker();
        let a = TestElement::new(0, 0, 100, 100);
        let b = TestElement::new(50, 50, 100, 100);
        frame(&mut tracker, &[a.same(), b.same()]);

        let (damage, _) = frame(&mut tracker, &[b.same(), a.same()]);
        let overlap = Rectangle::new((50, 50).into(), (50, 50).into());
        assert!(
            Rectangle::subtract_rects_many([overlap], damage.iter().copied()).is_empty(),
            "{damage:?}"
        );
    }

    #[test]
    fn transparent_element_going_away_adds_no_damage() {
        let mut tracker = tracker();
        let window = TestElement::new(0, 0, 100, 100);
        frame(&mut tracker, &[window.same()]);

        let damage_only = TestElement::new(150, 150, 10, 10).transparent();
        let (damage, _) = frame(&mut tracker, &[damage_only.same(), window.same()]);
        assert_eq!(damage, vec![damage_only.geometry]);

        let (damage, _) = frame(&mut tracker, &[window.same()]);
        assert!(damage.is_empty());
    }

    #[test]
    fn effect_ignores_a_recapture_above_it() {
        let mut tracker = tracker();
        let upper = TestElement::new(0, 0, 200, 40).effect(10);
        let window = TestElement::new(0, 20, 100, 100);
        let lower = TestElement::new(0, 55, 200, 145).effect(10);
        frame(&mut tracker, &[upper.same(), window.same(), lower.same()]);

        // The window is under `upper` but over `lower`: only `upper` reads it.
        let (_, states) = frame(&mut tracker, &[upper.same(), window.changed(), lower.same()]);
        assert!(needs_capture(&states, &upper));
        assert!(!needs_capture(&states, &lower));
    }

    #[test]
    fn effect_sees_a_recapture_below_it() {
        let mut tracker = tracker();
        let upper = TestElement::new(0, 0, 200, 30).effect(0);
        let lower = TestElement::new(0, 20, 200, 100).effect(0);
        let window = TestElement::new(0, 100, 50, 20);
        frame(&mut tracker, &[upper.same(), lower.same(), window.same()]);

        // Only `lower` reads the window, but its new output is under `upper`.
        let (_, states) = frame(&mut tracker, &[upper.same(), lower.same(), window.changed()]);
        assert!(needs_capture(&states, &lower));
        assert!(needs_capture(&states, &upper));
    }
}
