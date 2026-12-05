#![expect(missing_docs, reason = "Not all docs are written yet, see #3492.")]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc(
    html_logo_url = "https://bevyengine.org/assets/icon.png",
    html_favicon_url = "https://bevyengine.org/assets/icon.png"
)]

//! Provides rendering functionality for `bevy_ui`.

pub mod box_shadow;
pub mod clipping;
mod gradient;
mod image;
pub use image::ImageNodeAssetChangedSystems;
mod pipeline;
pub mod render_pass;
mod text;
pub mod ui_material;
mod ui_material_pipeline;
pub mod ui_texture_slice_pipeline;

#[cfg(feature = "bevy_ui_debug")]
mod debug_overlay;

use bevy_a11y::AccessibilitySystems;
use bevy_camera::visibility::InheritedVisibility;
use bevy_camera::{Camera, Camera2d, Camera3d, RenderTarget};
use bevy_ecs::entity::{EntityHashMap, EntityHashSet, EntityIndexMap};
use bevy_reflect::prelude::ReflectDefault;
use bevy_reflect::Reflect;
use bevy_render::camera::{extract_cameras, CameraMainPassTextureFormats};
use bevy_render::sync_world::{MainEntityHashMap, MainEntityHashSet};
use bevy_shader::load_shader_library;
use bevy_sprite_render::SpriteAssetEvents;
use bevy_ui::widget::{
    ImageNode, ImageNodeSize, InlineImage, NodeImageMode, Text, TextShadow, ViewportNode,
};
use bevy_ui::{
    BackgroundColor, BackgroundGradient, BorderColor, BorderGradient, BoxShadow, CalculatedClip,
    ComputedNode, ComputedStackIndex, ComputedUiTargetCamera, Display, Node, OuterColor, Outline,
    ResolvedBorderRadius, UiGlobalTransform, UiSystems, VisualBox,
};

use bevy_app::prelude::*;
use bevy_asset::{AssetEvent, AssetEventSystems, AssetId, Assets};
use bevy_color::{Alpha, ColorToComponents, LinearRgba};
use bevy_core_pipeline::schedule::{Core2d, Core2dSystems, Core3d, Core3dSystems};
use bevy_core_pipeline::upscaling::upscaling;
use bevy_ecs::prelude::*;
use bevy_ecs::schedule::IntoScheduleConfigs;
use bevy_ecs::system::SystemParam;
use bevy_image::{prelude::*, TRANSPARENT_IMAGE_HANDLE};
use bevy_math::{proj, Affine2, FloatOrd, Rect, UVec4, Vec2};
use bevy_render::{
    render_asset::RenderAssets,
    render_phase::{
        sort_phase_system, AddRenderCommand, DrawFunctionId, DrawFunctions, PhaseItem,
        PhaseItemExtraIndex, ViewSortedRenderPhases,
    },
    render_resource::*,
    renderer::{RenderDevice, RenderQueue},
    sync_world::{MainEntity, RenderEntity},
    texture::GpuImage,
    view::{ExtractedView, RetainedViewEntity, ViewUniforms},
    Extract, ExtractSchedule, GpuResourceAppExt, Render, RenderApp, RenderStartup, RenderSystems,
};
use bevy_sprite::BorderRect;
#[cfg(feature = "bevy_ui_debug")]
pub use debug_overlay::{GlobalUiDebugOptions, UiDebugOptions};

use gradient::GradientPlugin;

use bevy_platform::collections::{hash_map::Entry, HashMap, HashSet};
use bevy_text::{
    ComputedTextBlock, EditableText, InlineBox, PositionedGlyph, Strikethrough, StrikethroughColor,
    TextBackgroundColor, TextColor, TextCursorStyle, TextLayoutInfo, TextSpan, Underline,
    UnderlineColor,
};
use bevy_transform::components::GlobalTransform;
use box_shadow::BoxShadowPlugin;
use bytemuck::{Pod, Zeroable};
use core::ops::Range;
use std::mem;

pub use pipeline::*;
pub use render_pass::*;
pub use ui_material_pipeline::*;
use ui_texture_slice_pipeline::UiTextureSlicerPlugin;

use crate::clipping::clip_polygon;
use crate::shader_flags::INVERT;
use crate::text::{calculate_text_scroll_clip, extract_preedit_underlines, extract_text_cursor};

pub mod prelude {
    #[cfg(feature = "bevy_ui_debug")]
    pub use crate::debug_overlay::{GlobalUiDebugOptions, UiDebugOptions};

    pub use crate::{
        ui_material::*, ui_material_pipeline::UiMaterialPlugin, BoxShadowSamples, UiAntiAlias,
    };
}

/// Local Z offsets of "extracted nodes" for a given entity. These exist to allow rendering multiple "extracted nodes"
/// for a given source entity (ex: render both a background color _and_ a custom material for a given node).
///
/// When possible these offsets should be defined in _this_ module to ensure z-index coordination across contexts.
/// When this is _not_ possible, pick a suitably unique index unlikely to clash with other things (ex: `0.1826823` not `0.1`).
///
/// Offsets should be unique for a given node entity to avoid z fighting.
/// These should pretty much _always_ be larger than -0.5 and smaller than 0.5 to avoid clipping into nodes
/// above / below the current node in the stack.
///
/// A z-index of 0.0 is the baseline, which is used as the primary "background color" of the node.
///
/// Note that nodes "stack" on each other, so a negative offset on the node above could clip _into_
/// a positive offset on a node below.
pub mod stack_z_offsets {
    pub const BOX_SHADOW: f32 = -0.1;
    pub const BACKGROUND_COLOR: f32 = 0.0;
    pub const BORDER: f32 = 0.01;
    pub const GRADIENT: f32 = 0.02;
    pub const BORDER_GRADIENT: f32 = 0.03;
    pub const IMAGE: f32 = 0.04;
    pub const MATERIAL: f32 = 0.05;
    pub const TEXT_SELECTION: f32 = 0.055;
    pub const TEXT: f32 = 0.06;
    pub const TEXT_STRIKETHROUGH: f32 = 0.07;
    pub const TEXT_CURSOR: f32 = 0.08;
    pub const INLINE_IMAGE: f32 = 0.09;
}

#[derive(Debug, Hash, PartialEq, Eq, Clone, SystemSet)]
pub enum RenderUiSystems {
    ExtractChanges,
    ExtractCameraViews,
    ExtractBoxShadows,
    ExtractBackgrounds,
    ExtractImages,
    ExtractTextureSlice,
    ExtractBorders,
    ExtractViewportNodes,
    ExtractTextBackgrounds,
    ExtractTextShadows,
    ExtractText,
    ExtractCursor,
    ExtractDebug,
    ExtractGradient,
    ExtractInlineImages,
}

/// Marker for controlling whether UI is rendered with or without anti-aliasing
/// in a camera. By default, UI is always anti-aliased.
///
/// **Note:** This does not affect text anti-aliasing. For that, use the `font_smoothing` property of the [`TextFont`](bevy_text::TextFont) component.
///
/// ```
/// use bevy_camera::prelude::*;
/// use bevy_ecs::prelude::*;
/// use bevy_ui::prelude::*;
/// use bevy_ui_render::prelude::*;
///
/// fn spawn_camera(mut commands: Commands) {
///     commands.spawn((
///         Camera2d,
///         // This will cause all UI in this camera to be rendered without
///         // anti-aliasing
///         UiAntiAlias::Off,
///     ));
/// }
/// ```
#[derive(Component, Clone, Copy, Default, Debug, Reflect, Eq, PartialEq)]
#[reflect(Component, Default, PartialEq, Clone)]
pub enum UiAntiAlias {
    /// UI will render with anti-aliasing
    #[default]
    On,
    /// UI will render without anti-aliasing
    Off,
}

/// Number of shadow samples.
/// A larger value will result in higher quality shadows.
/// Default is 4, values higher than ~10 offer diminishing returns.
///
/// ```
/// use bevy_camera::prelude::*;
/// use bevy_ecs::prelude::*;
/// use bevy_ui::prelude::*;
/// use bevy_ui_render::prelude::*;
///
/// fn spawn_camera(mut commands: Commands) {
///     commands.spawn((
///         Camera2d,
///         BoxShadowSamples(6),
///     ));
/// }
/// ```
#[derive(Component, Clone, Copy, Debug, Reflect, Eq, PartialEq)]
#[reflect(Component, Default, PartialEq, Clone)]
pub struct BoxShadowSamples(pub u32);

impl Default for BoxShadowSamples {
    fn default() -> Self {
        Self(4)
    }
}

#[derive(Default)]
pub struct UiRenderPlugin;

impl Plugin for UiRenderPlugin {
    fn build(&self, app: &mut App) {
        load_shader_library!(app, "ui.wesl");

        #[cfg(feature = "bevy_ui_debug")]
        app.init_resource::<GlobalUiDebugOptions>();

        app.add_systems(
            PostUpdate,
            (
                image::mark_images_as_changed_if_their_assets_changed,
                image::update_texture_atlas_layout_components,
            )
                .chain()
                .in_set(ImageNodeAssetChangedSystems)
                .after(UiSystems::Content)
                .after(AssetEventSystems)
                .after(AccessibilitySystems::Update),
        );

        let Some(render_app) = app.get_sub_app_mut(RenderApp) else {
            return;
        };

        render_app
            .init_gpu_resource::<SpecializedRenderPipelines<UiPipeline>>()
            .init_gpu_resource::<ImageNodeBindGroups>()
            .init_gpu_resource::<UiMeta>()
            .init_resource::<RetainedUiPhase>()
            .init_resource::<ExtractedUiNodes>()
            .allow_ambiguous_resource::<ExtractedUiNodes>()
            .init_resource::<DrawFunctions<TransparentUi>>()
            .init_resource::<ViewSortedRenderPhases<TransparentUi>>()
            .allow_ambiguous_resource::<ViewSortedRenderPhases<TransparentUi>>()
            .add_render_command::<TransparentUi, DrawUi>()
            .configure_sets(
                ExtractSchedule,
                (
                    RenderUiSystems::ExtractChanges,
                    RenderUiSystems::ExtractCameraViews,
                    RenderUiSystems::ExtractBoxShadows,
                    RenderUiSystems::ExtractBackgrounds,
                    RenderUiSystems::ExtractViewportNodes,
                    RenderUiSystems::ExtractImages,
                    RenderUiSystems::ExtractTextureSlice,
                    RenderUiSystems::ExtractBorders,
                    RenderUiSystems::ExtractTextBackgrounds,
                    RenderUiSystems::ExtractTextShadows,
                    RenderUiSystems::ExtractText,
                    RenderUiSystems::ExtractCursor,
                    RenderUiSystems::ExtractDebug,
                    RenderUiSystems::ExtractInlineImages,
                )
                    .chain_weak(),
            )
            .add_systems(RenderStartup, init_ui_pipeline)
            .add_systems(
                ExtractSchedule,
                (
                    extract_uinode_changes.in_set(RenderUiSystems::ExtractChanges),
                    extract_ui_camera_view
                        .after(extract_cameras)
                        .in_set(RenderUiSystems::ExtractCameraViews),
                    extract_uinode_background_colors.in_set(RenderUiSystems::ExtractBackgrounds),
                    extract_uinode_images.in_set(RenderUiSystems::ExtractImages),
                    extract_uinode_borders.in_set(RenderUiSystems::ExtractBorders),
                    extract_viewport_nodes.in_set(RenderUiSystems::ExtractViewportNodes),
                    extract_text_decorations.in_set(RenderUiSystems::ExtractTextBackgrounds),
                    extract_text_shadows.in_set(RenderUiSystems::ExtractTextShadows),
                    extract_text_sections.in_set(RenderUiSystems::ExtractText),
                    extract_text_cursor.in_set(RenderUiSystems::ExtractCursor),
                    extract_preedit_underlines.in_set(RenderUiSystems::ExtractCursor),
                    extract_inline_images.in_set(RenderUiSystems::ExtractInlineImages),
                    #[cfg(feature = "bevy_ui_debug")]
                    debug_overlay::extract_debug_overlay.in_set(RenderUiSystems::ExtractDebug),
                ),
            )
            .add_systems(
                Render,
                (
                    queue_uinodes.in_set(RenderSystems::Queue),
                    sort_phase_system::<TransparentUi>.in_set(RenderSystems::PhaseSort),
                    prepare_uinodes.in_set(RenderSystems::PrepareBindGroups),
                ),
            )
            .add_systems(
                Core2d,
                ui_pass.after(Core2dSystems::PostProcess).before(upscaling),
            )
            .add_systems(
                Core3d,
                ui_pass.after(Core3dSystems::PostProcess).before(upscaling),
            );

        app.add_plugins(UiTextureSlicerPlugin);
        app.add_plugins(GradientPlugin);
        app.add_plugins(BoxShadowPlugin);
    }
}

#[derive(SystemParam)]
pub struct UiCameraMap<'w, 's> {
    mapping: Query<'w, 's, RenderEntity>,
}

impl<'w, 's> UiCameraMap<'w, 's> {
    /// Creates a [`UiCameraMapper`] for performing repeated camera-to-render-entity lookups.
    ///
    /// The last successful mapping is cached to avoid redundant queries.
    pub fn get_mapper(&'w self) -> UiCameraMapper<'w, 's> {
        UiCameraMapper {
            mapping: &self.mapping,
            camera_entity: None,
            render_entity: None,
        }
    }
}

/// Helper for mapping UI target camera entities to their corresponding render entities,
/// with caching to avoid repeated lookups for the same camera.
pub struct UiCameraMapper<'w, 's> {
    mapping: &'w Query<'w, 's, RenderEntity>,
    /// Cached camera entity from the last successful `map` call.
    camera_entity: Option<Entity>,
    /// Cached camera entity from the last successful `map` call.
    render_entity: Option<Entity>,
}

impl<'w, 's> UiCameraMapper<'w, 's> {
    /// Returns the render entity corresponding to the given [`ComputedUiTargetCamera`]'s camera, or none if no corresponding entity was found.
    pub fn map(&mut self, computed_target: &ComputedUiTargetCamera) -> Option<Entity> {
        let camera_entity = computed_target.get()?;
        if self.camera_entity != Some(camera_entity) {
            let new_render_camera_entity = self.mapping.get(camera_entity).ok()?;
            self.render_entity = Some(new_render_camera_entity);
            self.camera_entity = Some(camera_entity);
        }

        self.render_entity
    }

    /// Returns the cached camera entity from the last successful `map` call.
    pub fn current_camera(&self) -> Option<Entity> {
        self.camera_entity
    }
}

pub struct ExtractedUiNode {
    pub z_order: f32,
    pub image: AssetId<Image>,
    pub clip: Option<CalculatedClip>,
    pub item: ExtractedUiItem,
    pub transform: Affine2,
}

/// The type of UI node.
/// This is used to determine how to render the UI node.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NodeType {
    Rect,
    Inverted,
    Border(u32), // shader flags
}

pub enum ExtractedUiItem {
    Node {
        color: LinearRgba,
        rect: Rect,
        atlas_scaling: Option<Vec2>,
        flip_x: bool,
        flip_y: bool,
        /// Border radius of the UI node.
        /// Ordering: top left, top right, bottom right, bottom left.
        border_radius: ResolvedBorderRadius,
        /// Border thickness of the UI node.
        /// Ordering: left, top, right, bottom.
        border: BorderRect,
        node_type: NodeType,
    },
    /// A contiguous sequence of text glyphs from the same section
    Glyphs {
        /// The color, position, and UV rect of each glyph.
        glyphs: Vec<ExtractedGlyph>,
    },
}

pub struct ExtractedGlyph {
    pub color: LinearRgba,
    pub translation: Vec2,
    pub rect: Rect,
}

/// The list of UI nodes, as well as the set of nodes that changed.
///
/// This is a two-level data structure so that we can quickly remove all
/// gradients associated with a main-world entity when it changes.
#[derive(Resource, Default)]
pub struct ExtractedUiNodes {
    /// The list of UI nodes grouped by their main-world entity, along with
    /// each group's target camera entity.
    ///
    /// This is a two-level data structure so that we can quickly remove all UI
    /// nodes associated with a main-world entity when it changes.
    pub uinodes: MainEntityHashMap<(Entity, EntityIndexMap<ExtractedUiNode>)>,
    /// UI nodes that changed this frame.
    pub changed: MainEntityHashSet,
}

/// A query filter that matches all UI nodes.
type UiNodeQueryFilter = (
    With<ComputedNode>,
    With<ComputedStackIndex>,
    With<UiGlobalTransform>,
    With<InheritedVisibility>,
    With<ComputedUiTargetCamera>,
);

// Note: Whenever you add a new component that affects UI rendering, make sure
// to add a `Changed` query filter and a reference to the `RemovedComponents`
// resource to `extract_uinode_changes` below.
//
// Note: We don't have to match on `AssetChanged` for images or texture atlas
// layouts because the
// `bevy_ui::widget::mark_images_as_changed_as_their_assets_changed` image marks
// the `ImageNode` for us automatically as changed when those assets change.

/// A render-world system that scans for any UI nodes that have changed and
/// removes the render world data associated with them.
pub fn extract_uinode_changes(
    mut commands: Commands,
    mut extracted_uinodes: ResMut<ExtractedUiNodes>,
    all_uinodes_query: Extract<Query<Entity, UiNodeQueryFilter>>,
    changed_uinodes_query: Extract<
        Query<
            Entity,
            (
                UiNodeQueryFilter,
                Or<(
                    Or<(
                        Changed<ComputedNode>,
                        Changed<ComputedStackIndex>,
                        Changed<UiGlobalTransform>,
                        Changed<InheritedVisibility>,
                        Changed<CalculatedClip>,
                        Changed<ComputedUiTargetCamera>,
                        Changed<BackgroundColor>,
                        Changed<OuterColor>,
                    )>,
                    Or<(
                        Changed<ImageNode>,
                        Changed<ImageNodeSize>,
                        Changed<BorderColor>,
                        Changed<Outline>,
                        Changed<ViewportNode>,
                        Changed<ComputedTextBlock>,
                        Changed<TextColor>,
                        Changed<TextLayoutInfo>,
                    )>,
                    Or<(
                        Changed<TextCursorStyle>,
                        Changed<TextShadow>,
                        Changed<BackgroundGradient>,
                        Changed<BorderGradient>,
                        Changed<BoxShadow>,
                        Changed<EditableText>,
                        Changed<Underline>,
                        Changed<Strikethrough>,
                    )>,
                    Or<(Changed<StrikethroughColor>, Changed<UnderlineColor>)>,
                )>,
            ),
        >,
    >,
    #[cfg(feature = "bevy_ui_debug")] changed_debug_options_query: Extract<
        Query<Entity, (UiNodeQueryFilter, Changed<UiDebugOptions>)>,
    >,
    text_span_query: Extract<
        Query<
            Entity,
            (
                Or<(With<TextSpan>, With<InlineImage>)>,
                Or<(
                    Changed<InlineImage>,
                    Changed<TextColor>,
                    Changed<TextBackgroundColor>,
                    Changed<Underline>,
                    Changed<Strikethrough>,
                    Changed<StrikethroughColor>,
                    Changed<UnderlineColor>,
                )>,
            ),
        >,
    >,
    text_span_parent_query: Extract<Query<&ChildOf, Or<(With<TextSpan>, With<InlineBox>)>>>,
    text_query: Extract<Query<Entity, With<Text>>>,
    (
        mut removed_computed_node_query,
        mut removed_computed_stack_index_query,
        mut removed_ui_global_transform_query,
        mut removed_inherited_visibility_query,
        mut removed_calculated_clip_query,
        mut removed_computed_ui_target_camera_query,
        mut removed_background_color_query,
        mut removed_outer_color_query,
    ): (
        Extract<RemovedComponents<ComputedNode>>,
        Extract<RemovedComponents<ComputedStackIndex>>,
        Extract<RemovedComponents<UiGlobalTransform>>,
        Extract<RemovedComponents<InheritedVisibility>>,
        Extract<RemovedComponents<CalculatedClip>>,
        Extract<RemovedComponents<ComputedUiTargetCamera>>,
        Extract<RemovedComponents<BackgroundColor>>,
        Extract<RemovedComponents<OuterColor>>,
    ),
    (
        mut removed_image_node_query,
        mut removed_image_node_size_query,
        mut removed_border_color_query,
        mut removed_outline_query,
        mut removed_viewport_node_query,
        mut removed_computed_text_block_query,
        mut removed_text_color_query,
        mut removed_text_layout_info_query,
    ): (
        Extract<RemovedComponents<ImageNode>>,
        Extract<RemovedComponents<ImageNodeSize>>,
        Extract<RemovedComponents<BorderColor>>,
        Extract<RemovedComponents<Outline>>,
        Extract<RemovedComponents<ViewportNode>>,
        Extract<RemovedComponents<ComputedTextBlock>>,
        Extract<RemovedComponents<TextColor>>,
        Extract<RemovedComponents<TextLayoutInfo>>,
    ),
    (
        mut removed_text_cursor_style_query,
        mut removed_text_shadow_query,
        mut removed_background_gradient_query,
        mut removed_border_gradient_query,
        mut removed_box_shadow_query,
        mut removed_editable_text_query,
        mut removed_underline_query,
        mut removed_strikethrough_query,
    ): (
        Extract<RemovedComponents<TextCursorStyle>>,
        Extract<RemovedComponents<TextShadow>>,
        Extract<RemovedComponents<BackgroundGradient>>,
        Extract<RemovedComponents<BorderGradient>>,
        Extract<RemovedComponents<BoxShadow>>,
        Extract<RemovedComponents<EditableText>>,
        Extract<RemovedComponents<Underline>>,
        Extract<RemovedComponents<Strikethrough>>,
    ),
    (
        mut removed_strikethrough_color_query,
        mut removed_underline_color_query,
        mut removed_inline_image_query,
    ): (
        Extract<RemovedComponents<StrikethroughColor>>,
        Extract<RemovedComponents<UnderlineColor>>,
        Extract<RemovedComponents<InlineImage>>,
    ),
    #[cfg(feature = "bevy_ui_debug")] mut removed_debug_options_query: Extract<
        RemovedComponents<UiDebugOptions>,
    >,
    #[cfg(feature = "bevy_ui_debug")] global_ui_debug_options: Extract<Res<GlobalUiDebugOptions>>,
    mut extra_nodes_to_invalidate: Local<MainEntityHashSet>,
) {
    extracted_uinodes.changed.clear();

    // If the debug options changed, we wipe everything.
    // That's a bit coarse-grained, but having the debug options change is rare
    // and should only happen in, well, debugging.
    #[cfg(feature = "bevy_ui_debug")]
    let must_wipe_all_nodes = global_ui_debug_options.is_changed();
    #[cfg(not(feature = "bevy_ui_debug"))]
    let must_wipe_all_nodes = false;

    if must_wipe_all_nodes {
        for main_entity in &all_uinodes_query {
            process_changed_entity(
                main_entity.into(),
                &mut commands,
                &text_span_parent_query,
                &text_query,
                &mut extracted_uinodes,
                Some(&mut extra_nodes_to_invalidate),
            );
        }
    } else {
        // Go through all nodes that have changed and invalidate any render world
        // data associated with them.
        for main_entity in changed_uinodes_query
            .iter()
            .chain(text_span_query.iter())
            .chain(removed_computed_node_query.read())
            .chain(removed_computed_stack_index_query.read())
            .chain(removed_ui_global_transform_query.read())
            .chain(removed_inherited_visibility_query.read())
            .chain(removed_calculated_clip_query.read())
            .chain(removed_computed_ui_target_camera_query.read())
            .chain(removed_background_color_query.read())
            .chain(removed_outer_color_query.read())
            .chain(removed_image_node_query.read())
            .chain(removed_image_node_size_query.read())
            .chain(removed_border_color_query.read())
            .chain(removed_outline_query.read())
            .chain(removed_viewport_node_query.read())
            .chain(removed_computed_text_block_query.read())
            .chain(removed_text_color_query.read())
            .chain(removed_text_layout_info_query.read())
            .chain(removed_text_cursor_style_query.read())
            .chain(removed_text_shadow_query.read())
            .chain(removed_background_gradient_query.read())
            .chain(removed_border_gradient_query.read())
            .chain(removed_box_shadow_query.read())
            .chain(removed_editable_text_query.read())
            .chain(removed_underline_query.read())
            .chain(removed_strikethrough_query.read())
            .chain(removed_strikethrough_color_query.read())
            .chain(removed_underline_color_query.read())
            .chain(removed_inline_image_query.read())
        {
            process_changed_entity(
                main_entity.into(),
                &mut commands,
                &text_span_parent_query,
                &text_query,
                &mut extracted_uinodes,
                Some(&mut extra_nodes_to_invalidate),
            );
        }

        // Process nodes that have changed debug options too, if that feature is
        // enabled.
        #[cfg(feature = "bevy_ui_debug")]
        for main_entity in changed_debug_options_query
            .iter()
            .chain(removed_debug_options_query.read())
        {
            process_changed_entity(
                main_entity.into(),
                &mut commands,
                &text_span_parent_query,
                &text_query,
                &mut extracted_uinodes,
                Some(&mut extra_nodes_to_invalidate),
            );
        }
    }

    for main_entity in extra_nodes_to_invalidate.drain() {
        process_changed_entity(
            main_entity,
            &mut commands,
            &text_span_parent_query,
            &text_query,
            &mut extracted_uinodes,
            None,
        );
    }

    fn process_changed_entity(
        mut main_entity: MainEntity,
        commands: &mut Commands,
        text_span_parent_query: &Query<&ChildOf, Or<(With<TextSpan>, With<InlineBox>)>>,
        text_query: &Query<Entity, With<Text>>,
        extracted_uinodes: &mut ExtractedUiNodes,
        maybe_extra_nodes_to_invalidate: Option<&mut MainEntityHashSet>,
    ) {
        // Mark the node as changed so that the other `extract_` systems will
        // know to process it.
        extracted_uinodes.changed.insert(main_entity);

        if let Some((_, mut render_entities)) = extracted_uinodes.uinodes.remove(&main_entity) {
            for (render_entity, _) in render_entities.drain(..) {
                commands.entity(render_entity).despawn();
            }
        }

        // If this node is a `TextSpan`, then we need to invalidate the ancestor
        // `Text` node too. This is because `extract_text_decorations` only
        // looks at the `text_background_colors_query` for the text spans if the
        // `uinode_query` that it's iterating over matched the ancestor `Text`
        // node.
        if let Some(extra_nodes_to_invalidate) = maybe_extra_nodes_to_invalidate
            && let Ok(parent) = text_span_parent_query.get(main_entity.entity())
        {
            main_entity = parent.parent().into();
            loop {
                if text_query.contains(main_entity.entity()) {
                    extra_nodes_to_invalidate.insert(main_entity);
                    break;
                }
                match text_span_parent_query.get(main_entity.entity()) {
                    Ok(parent) => main_entity = parent.parent().into(),
                    Err(_) => break,
                }
            }
        }
    }
}

pub fn extract_uinode_background_colors(
    mut commands: Commands,
    extracted_uinodes: ResMut<ExtractedUiNodes>,
    uinode_query: Extract<
        Query<(
            Entity,
            &ComputedNode,
            &ComputedStackIndex,
            &UiGlobalTransform,
            &InheritedVisibility,
            Option<&CalculatedClip>,
            &ComputedUiTargetCamera,
            &BackgroundColor,
            Option<&OuterColor>,
        )>,
    >,
    camera_map: Extract<UiCameraMap>,
) {
    let extracted_uinodes = extracted_uinodes.into_inner();
    let mut camera_mapper = camera_map.get_mapper();

    for (
        entity,
        uinode,
        stack_index,
        transform,
        inherited_visibility,
        clip,
        camera,
        background_color,
        maybe_outer_color,
    ) in extracted_uinodes
        .changed
        .iter()
        .flat_map(|main_entity| uinode_query.get(main_entity.entity()).ok())
    {
        // Skip invisible backgrounds
        if !inherited_visibility.get()
            || (background_color.is_fully_transparent()
                && maybe_outer_color.is_none_or(|outer| outer.is_fully_transparent()))
            || uinode.is_empty()
        {
            continue;
        }

        let extracted_sub_uinodes = match extracted_uinodes.uinodes.entry(entity.into()) {
            Entry::Occupied(entry) => &mut entry.into_mut().1,
            Entry::Vacant(entry) => {
                let Some(extracted_camera_entity) = camera_mapper.map(camera) else {
                    continue;
                };
                &mut entry
                    .insert((extracted_camera_entity, Default::default()))
                    .1
            }
        };

        if !background_color.is_fully_transparent() {
            extracted_sub_uinodes.insert(
                commands.spawn_empty().id(),
                ExtractedUiNode {
                    z_order: stack_index.0 as f32 + stack_z_offsets::BACKGROUND_COLOR,
                    clip: clip.cloned(),
                    image: AssetId::default(),
                    transform: transform.into(),
                    item: ExtractedUiItem::Node {
                        color: background_color.0.into(),
                        rect: Rect {
                            min: Vec2::ZERO,
                            max: uinode.size,
                        },
                        atlas_scaling: None,
                        flip_x: false,
                        flip_y: false,
                        border: uinode.border(),
                        border_radius: uinode.border_radius(),
                        node_type: NodeType::Rect,
                    },
                },
            );
        }

        if let Some(outer_color) = maybe_outer_color
            && !outer_color.0.is_fully_transparent()
        {
            extracted_sub_uinodes.insert(
                commands.spawn_empty().id(),
                ExtractedUiNode {
                    z_order: stack_index.0 as f32 + stack_z_offsets::BACKGROUND_COLOR,
                    clip: clip.cloned(),
                    image: AssetId::default(),
                    transform: transform.into(),
                    item: ExtractedUiItem::Node {
                        color: outer_color.0.into(),
                        rect: Rect {
                            min: Vec2::ZERO,
                            max: uinode.size,
                        },
                        atlas_scaling: None,
                        flip_x: false,
                        flip_y: false,
                        border: BorderRect::ZERO,
                        border_radius: uinode.border_radius(),
                        node_type: NodeType::Inverted,
                    },
                },
            );
        }
    }
}

pub fn extract_inline_images(
    mut commands: Commands,
    extracted_uinodes: ResMut<ExtractedUiNodes>,
    uinode_query: Extract<
        Query<(
            Entity,
            &TextLayoutInfo,
            &ComputedUiTargetCamera,
            &InheritedVisibility,
            &ComputedStackIndex,
            &UiGlobalTransform,
            Option<&CalculatedClip>,
            &ComputedNode,
        )>,
    >,
    inline_image_query: Extract<Query<&InlineImage, With<InlineBox>>>,
    camera_map: Extract<UiCameraMap>,
) {
    let extracted_uinodes = extracted_uinodes.into_inner();
    let mut camera_mapper = camera_map.get_mapper();
    for (entity, text_layout, camera, inherited_visibility, stack_index, transform, clip, uinode) in
        extracted_uinodes
            .changed
            .iter()
            .flat_map(|main_entity| uinode_query.get(main_entity.entity()).ok())
    {
        // Skip invisible images and empty nodes
        if !inherited_visibility.get() || uinode.is_empty() {
            continue;
        }

        let Some(extracted_camera_entity) = camera_mapper.map(camera) else {
            continue;
        };

        for (inline_entity, _, rect) in text_layout.inline_boxes.iter() {
            let Ok(image) = inline_image_query.get(*inline_entity) else {
                continue;
            };

            if rect.is_empty()
                || image.color.is_fully_transparent()
                || image.image.id() == TRANSPARENT_IMAGE_HANDLE.id()
            {
                continue;
            }

            extracted_uinodes
                .uinodes
                .entry(entity.into())
                .or_insert_with(|| (extracted_camera_entity, Default::default()))
                .1
                .insert(
                    commands.spawn_empty().id(),
                    ExtractedUiNode {
                        z_order: stack_index.0 as f32 + stack_z_offsets::INLINE_IMAGE,
                        clip: clip.cloned(),
                        image: image.image.id(),
                        transform: Affine2::from(*transform)
                            * Affine2::from_translation(uinode.content_box().min + rect.center()),
                        item: ExtractedUiItem::Node {
                            color: image.color.into(),
                            rect: Rect {
                                min: Vec2::ZERO,
                                max: rect.size(),
                            },
                            atlas_scaling: None,
                            flip_x: image.flip_x,
                            flip_y: image.flip_y,
                            border: BorderRect::ZERO,
                            border_radius: ResolvedBorderRadius::ZERO,
                            node_type: NodeType::Rect,
                        },
                    },
                );
        }
    }
}

pub fn extract_uinode_images(
    mut commands: Commands,
    extracted_uinodes: ResMut<ExtractedUiNodes>,
    texture_atlases: Extract<Res<Assets<TextureAtlasLayout>>>,
    uinode_query: Extract<
        Query<(
            Entity,
            &ComputedNode,
            &ComputedStackIndex,
            &UiGlobalTransform,
            &InheritedVisibility,
            Option<&CalculatedClip>,
            &ComputedUiTargetCamera,
            &ImageNode,
            &ImageNodeSize,
        )>,
    >,
    camera_map: Extract<UiCameraMap>,
) {
    let extracted_uinodes = extracted_uinodes.into_inner();
    let mut camera_mapper = camera_map.get_mapper();

    for (
        entity,
        uinode,
        stack_index,
        transform,
        inherited_visibility,
        clip,
        camera,
        image,
        image_size,
    ) in extracted_uinodes
        .changed
        .iter()
        .flat_map(|main_entity| uinode_query.get(main_entity.entity()).ok())
    {
        let visual_box = match image.visual_box {
            VisualBox::ContentBox => uinode.content_box(),
            VisualBox::PaddingBox => uinode.padding_box(),
            VisualBox::BorderBox => uinode.border_box(),
        };

        // Skip invisible images
        if !inherited_visibility.get()
            || image.color.is_fully_transparent()
            || image.image.id() == TRANSPARENT_IMAGE_HANDLE.id()
            || image.image_mode.uses_slices()
            || visual_box.size().cmple(Vec2::ZERO).any()
        {
            continue;
        }

        let Some(extracted_camera_entity) = camera_mapper.map(camera) else {
            continue;
        };

        let size = if matches!(image.image_mode, NodeImageMode::Auto) {
            let source = image_size.size().as_vec2();
            if source.cmple(Vec2::ZERO).any() {
                visual_box.size()
            } else {
                source * (visual_box.size() / source).min_element()
            }
        } else {
            visual_box.size()
        };

        // The node's border radius is subtracted from the visual box target's edge insets
        // and then clamped to get the corner radius for the image. Ideally this should be handled
        // on the GPU, but that might need changes to `ui.wesl`'s UV calculations.
        let mut inset = match image.visual_box {
            VisualBox::ContentBox => uinode.content_inset(),
            VisualBox::PaddingBox => uinode.border(),
            VisualBox::BorderBox => BorderRect::ZERO,
        };
        let image_inset = 0.5 * (visual_box.size() - size);
        inset.min_inset += image_inset;
        inset.max_inset += image_inset;

        let radius = uinode.border_radius();
        let clamped_radius = ResolvedBorderRadius {
            top_left: (radius.top_left - inset.min_inset).clamp(Vec2::ZERO, 0.5 * size),
            top_right: (radius.top_right - Vec2::new(inset.max_inset.x, inset.min_inset.y))
                .clamp(Vec2::ZERO, 0.5 * size),
            bottom_right: (radius.bottom_right - inset.max_inset).clamp(Vec2::ZERO, 0.5 * size),
            bottom_left: (radius.bottom_left - Vec2::new(inset.min_inset.x, inset.max_inset.y))
                .clamp(Vec2::ZERO, 0.5 * size),
        };

        let atlas_rect = image
            .texture_atlas
            .as_ref()
            .and_then(|s| s.texture_rect(&texture_atlases))
            .map(|r| r.as_rect());

        let mut rect = match (atlas_rect, image.rect) {
            (None, None) => Rect {
                min: Vec2::ZERO,
                max: size,
            },
            (None, Some(image_rect)) => image_rect,
            (Some(atlas_rect), None) => atlas_rect,
            (Some(atlas_rect), Some(mut image_rect)) => {
                image_rect.min += atlas_rect.min;
                image_rect.max += atlas_rect.min;
                image_rect
            }
        };

        let atlas_scaling = if atlas_rect.is_some() || image.rect.is_some() {
            let atlas_scaling = size / rect.size();
            rect.min *= atlas_scaling;
            rect.max *= atlas_scaling;
            Some(atlas_scaling)
        } else {
            None
        };

        extracted_uinodes
            .uinodes
            .entry(entity.into())
            .or_insert_with(|| (extracted_camera_entity, Default::default()))
            .1
            .insert(
                commands.spawn_empty().id(),
                ExtractedUiNode {
                    z_order: stack_index.0 as f32 + stack_z_offsets::IMAGE,
                    clip: clip.cloned(),
                    image: image.image.id(),
                    transform: Affine2::from(*transform)
                        * Affine2::from_translation(visual_box.center()),
                    item: ExtractedUiItem::Node {
                        color: image.color.into(),
                        rect,
                        atlas_scaling,
                        flip_x: image.flip_x,
                        flip_y: image.flip_y,
                        border: BorderRect::ZERO,
                        border_radius: clamped_radius,
                        node_type: NodeType::Rect,
                    },
                },
            );
    }
}

pub fn extract_uinode_borders(
    mut commands: Commands,
    extracted_uinodes: ResMut<ExtractedUiNodes>,
    uinode_query: Extract<
        Query<(
            Entity,
            Option<&Node>,
            &ComputedNode,
            &ComputedStackIndex,
            &UiGlobalTransform,
            &InheritedVisibility,
            Option<&CalculatedClip>,
            &ComputedUiTargetCamera,
            AnyOf<(&BorderColor, &Outline)>,
        )>,
    >,
    camera_map: Extract<UiCameraMap>,
) {
    let extracted_uinodes = extracted_uinodes.into_inner();
    let image = AssetId::<Image>::default();
    let mut camera_mapper = camera_map.get_mapper();

    for (
        entity,
        node,
        computed_node,
        stack_index,
        transform,
        inherited_visibility,
        maybe_clip,
        camera,
        (maybe_border_color, maybe_outline),
    ) in extracted_uinodes
        .changed
        .iter()
        .flat_map(|main_entity| uinode_query.get(main_entity.entity()).ok())
    {
        // Skip invisible borders and removed nodes
        if !inherited_visibility.get() || node.is_some_and(|node| node.display == Display::None) {
            continue;
        }

        let Some(extracted_camera_entity) = camera_mapper.map(camera) else {
            continue;
        };

        // Don't extract borders with zero width along all edges
        if computed_node.border() != BorderRect::ZERO
            && let Some(border_color) = maybe_border_color
        {
            let border_colors = [
                border_color.left.to_linear(),
                border_color.top.to_linear(),
                border_color.right.to_linear(),
                border_color.bottom.to_linear(),
            ];

            const BORDER_FLAGS: [u32; 4] = [
                shader_flags::BORDER_LEFT,
                shader_flags::BORDER_TOP,
                shader_flags::BORDER_RIGHT,
                shader_flags::BORDER_BOTTOM,
            ];
            let mut completed_flags = 0;

            for (i, &color) in border_colors.iter().enumerate() {
                if color.is_fully_transparent() {
                    continue;
                }

                let mut border_flags = BORDER_FLAGS[i];

                if completed_flags & border_flags != 0 {
                    continue;
                }

                for j in i + 1..4 {
                    if color == border_colors[j] {
                        border_flags |= BORDER_FLAGS[j];
                    }
                }
                completed_flags |= border_flags;

                let node = ExtractedUiNode {
                    z_order: stack_index.0 as f32 + stack_z_offsets::BORDER,
                    image,
                    clip: maybe_clip.cloned(),
                    transform: transform.into(),
                    item: ExtractedUiItem::Node {
                        color,
                        rect: Rect {
                            max: computed_node.size(),
                            ..Default::default()
                        },
                        atlas_scaling: None,
                        flip_x: false,
                        flip_y: false,
                        border: computed_node.border(),
                        border_radius: computed_node.border_radius(),
                        node_type: NodeType::Border(border_flags),
                    },
                };

                extracted_uinodes
                    .uinodes
                    .entry(entity.into())
                    .or_insert_with(|| (extracted_camera_entity, Default::default()))
                    .1
                    .insert(commands.spawn_empty().id(), node);
            }
        }

        if computed_node.outline_width() <= 0. {
            continue;
        }

        if let Some(outline) = maybe_outline.filter(|outline| !outline.color.is_fully_transparent())
        {
            let outline_size = computed_node.outlined_node_size();
            extracted_uinodes
                .uinodes
                .entry(entity.into())
                .or_insert_with(|| (extracted_camera_entity, Default::default()))
                .1
                .insert(
                    commands.spawn_empty().id(),
                    ExtractedUiNode {
                        z_order: stack_index.0 as f32 + stack_z_offsets::BORDER,
                        image,
                        clip: maybe_clip.cloned(),
                        transform: transform.into(),
                        item: ExtractedUiItem::Node {
                            color: outline.color.into(),
                            rect: Rect {
                                max: outline_size,
                                ..Default::default()
                            },
                            atlas_scaling: None,
                            flip_x: false,
                            flip_y: false,
                            border: BorderRect::all(computed_node.outline_width()),
                            border_radius: computed_node.outline_radius(),
                            node_type: NodeType::Border(shader_flags::BORDER_ALL),
                        },
                    },
                );
        }
    }
}

/// The UI camera is "moved back" by this many units (plus the [`UI_CAMERA_TRANSFORM_OFFSET`]) and also has a view
/// distance of this many units. This ensures that with a left-handed projection,
/// as UI elements are "stacked on top of each other", they are within the camera's view
/// and have room to grow.
// TODO: Consider computing this value at runtime based on the maximum z-value.
const UI_CAMERA_FAR: f32 = 1000.0;

// This value is subtracted from the far distance for the camera's z-position to ensure nodes at z == 0.0 are rendered
// TODO: Evaluate if we still need this.
const UI_CAMERA_TRANSFORM_OFFSET: f32 = -0.1;

/// The ID of the subview associated with a camera on which UI is to be drawn.
///
/// When UI is present, cameras extract to two views: the main 2D/3D one and a
/// UI one. The main 2D or 3D camera gets subview 0, and the corresponding UI
/// camera gets this subview, 1.
const UI_CAMERA_SUBVIEW: u32 = 1;

/// A render-world component that lives on the main render target view and
/// specifies the corresponding UI view.
///
/// For example, if UI is being rendered to a 3D camera, this component lives on
/// the 3D camera and contains the entity corresponding to the UI view.
#[derive(Component)]
/// Entity id of the temporary render entity with the corresponding extracted UI view.
pub struct UiCameraView(pub Entity);

/// A render-world component that lives on the UI view and specifies the
/// corresponding main render target view.
///
/// For example, if the UI is being rendered to a 3D camera, this component
/// lives on the UI view and contains the entity corresponding to the 3D camera.
///
/// This is the inverse of [`UiCameraView`].
#[derive(Component)]
pub struct UiViewTarget(pub Entity);

/// Information that [`extract_ui_camera_view`] maintains about each view that
/// it has seen.
pub struct CachedUiViewData {
    /// The render-world [`ExtractedView`].
    extracted_view_entity: Entity,
    /// The unique, stable identifier for the view across frames.
    retained_view_entity: RetainedViewEntity,
}

/// Extracts all UI elements associated with a camera into the render world.
pub fn extract_ui_camera_view(
    mut commands: Commands,
    mut transparent_render_phases: ResMut<ViewSortedRenderPhases<TransparentUi>>,
    query: Extract<
        Query<
            (
                Entity,
                RenderEntity,
                &Camera,
                Option<&UiAntiAlias>,
                Option<&BoxShadowSamples>,
            ),
            Or<(With<Camera2d>, With<Camera3d>)>,
        >,
    >,
    main_pass_formats: Res<CameraMainPassTextureFormats>,
    mut live_entities: Local<HashSet<RetainedViewEntity>>,
    mut cached_ui_view_data: Local<MainEntityHashMap<CachedUiViewData>>,
    mut removed_cameras_query: Extract<RemovedComponents<Camera>>,
    mut cameras_updated_this_frame: Local<MainEntityHashSet>,
) {
    cameras_updated_this_frame.clear();
    for (main_entity, render_entity, camera, ui_anti_alias, shadow_samples) in &query {
        let main_entity = MainEntity::from(main_entity);
        let retained_view_entity = RetainedViewEntity::new(main_entity, None, UI_CAMERA_SUBVIEW);

        // ignore inactive cameras
        if let (Some(physical_viewport_rect), Some(target_size), Some(target_format)) = (
            camera.physical_viewport_rect(),
            camera.physical_target_size(),
            main_pass_formats.get(&render_entity).copied(),
        ) && target_size.x != 0
            && target_size.y != 0
            && camera.physical_viewport_size().is_some()
            && camera.is_active
        {
            cameras_updated_this_frame.insert(main_entity);
            transparent_render_phases.prepare_for_new_frame(retained_view_entity);

            // use a projection matrix with the origin in the top left instead of the bottom left that comes with OrthographicProjection
            let projection_matrix = proj::orthographic(
                0.0,
                physical_viewport_rect.width() as f32,
                physical_viewport_rect.height() as f32,
                0.0,
                0.0,
                UI_CAMERA_FAR,
            );
            // We use `UI_CAMERA_SUBVIEW` here so as not to conflict with the
            // main 3D or 2D camera, which will have subview index 0.
            // Creates the UI view.
            let extracted_view = ExtractedView {
                retained_view_entity,
                clip_from_view: projection_matrix,
                world_from_view: GlobalTransform::from_xyz(
                    0.0,
                    0.0,
                    UI_CAMERA_FAR + UI_CAMERA_TRANSFORM_OFFSET,
                ),
                clip_from_world: None,
                target_format,
                viewport: UVec4::from((physical_viewport_rect.min, physical_viewport_rect.size())),
                color_grading: Default::default(),
                invert_culling: false,
            };
            // Link to the main camera view.
            let ui_view_target_component = UiViewTarget(render_entity);

            let ui_camera_view = match cached_ui_view_data.get(&main_entity) {
                Some(cached_ui_view_data) => commands
                    .entity(cached_ui_view_data.extracted_view_entity)
                    .insert((extracted_view, ui_view_target_component))
                    .id(),
                None => commands
                    .spawn((extracted_view, ui_view_target_component))
                    .id(),
            };

            let mut entity_commands = commands
                .get_entity(render_entity)
                .expect("Camera entity wasn't synced.");
            // Link from the main 2D/3D camera view to the UI view.
            entity_commands.insert(UiCameraView(ui_camera_view));
            if let Some(ui_anti_alias) = ui_anti_alias {
                entity_commands.insert(*ui_anti_alias);
            }
            if let Some(shadow_samples) = shadow_samples {
                entity_commands.insert(*shadow_samples);
            }

            live_entities.insert(retained_view_entity);
            cached_ui_view_data.insert(
                main_entity,
                CachedUiViewData {
                    extracted_view_entity: ui_camera_view,
                    retained_view_entity,
                },
            );
            continue;
        }

        // If we got here, the camera no longer exists or is no longer
        // renderable. Remove its associated render-world data.
        commands
            .get_entity(render_entity)
            .expect("Camera entity wasn't synced.")
            .remove::<(UiCameraView, UiAntiAlias, BoxShadowSamples)>();
        live_entities.remove(&retained_view_entity);
        if let Some(cached_ui_view_data) = cached_ui_view_data.remove(&main_entity) {
            commands
                .entity(cached_ui_view_data.extracted_view_entity)
                .despawn();
        }
    }

    // Only remove the render-world data for a camera if we didn't handle the
    // camera above.
    // It's possible that the `Camera` component was removed and added in the
    // same frame.
    for main_entity in removed_cameras_query.read() {
        let main_entity = MainEntity::from(main_entity);
        if cameras_updated_this_frame.contains(&main_entity) {
            continue;
        }

        if let Some(cached_ui_view_data) = cached_ui_view_data.remove(&main_entity) {
            commands
                .entity(cached_ui_view_data.extracted_view_entity)
                .despawn();
            live_entities.remove(&cached_ui_view_data.retained_view_entity);
        }
    }

    // Clean up render phases belonging to cameras that no longer exist.
    transparent_render_phases.retain(|entity, _| live_entities.contains(entity));
}

pub fn extract_viewport_nodes(
    mut commands: Commands,
    extracted_uinodes: ResMut<ExtractedUiNodes>,
    camera_query: Extract<Query<(&Camera, &RenderTarget)>>,
    uinode_query: Extract<
        Query<(
            Entity,
            &ComputedNode,
            &ComputedStackIndex,
            &UiGlobalTransform,
            &InheritedVisibility,
            Option<&CalculatedClip>,
            &ComputedUiTargetCamera,
            &ViewportNode,
        )>,
    >,
    camera_map: Extract<UiCameraMap>,
) {
    let extracted_uinodes = extracted_uinodes.into_inner();
    let mut camera_mapper = camera_map.get_mapper();

    for (
        entity,
        uinode,
        stack_index,
        transform,
        inherited_visibility,
        clip,
        camera,
        viewport_node,
    ) in extracted_uinodes
        .changed
        .iter()
        .flat_map(|main_entity| uinode_query.get(main_entity.entity()).ok())
    {
        // Skip invisible images
        if !inherited_visibility.get() || uinode.is_empty() {
            continue;
        }

        let Some(extracted_camera_entity) = camera_mapper.map(camera) else {
            continue;
        };
        let Some(camera_entity) = viewport_node.camera else {
            continue;
        };

        let Some(image) = camera_query
            .get(camera_entity)
            .ok()
            .and_then(|(_, render_target)| render_target.as_image())
        else {
            continue;
        };

        extracted_uinodes
            .uinodes
            .entry(entity.into())
            .or_insert_with(|| (extracted_camera_entity, Default::default()))
            .1
            .insert(
                commands.spawn_empty().id(),
                ExtractedUiNode {
                    z_order: stack_index.0 as f32 + stack_z_offsets::IMAGE,
                    clip: clip.cloned(),
                    image: image.id(),
                    transform: transform.into(),
                    item: ExtractedUiItem::Node {
                        color: LinearRgba::WHITE,
                        rect: Rect {
                            min: Vec2::ZERO,
                            max: uinode.size,
                        },
                        atlas_scaling: None,
                        flip_x: false,
                        flip_y: false,
                        border: uinode.border(),
                        border_radius: uinode.border_radius(),
                        node_type: NodeType::Rect,
                    },
                },
            );
    }
}

pub fn extract_text_sections(
    mut commands: Commands,
    extracted_uinodes: ResMut<ExtractedUiNodes>,
    uinode_query: Extract<
        Query<(
            Entity,
            &ComputedNode,
            &ComputedStackIndex,
            &UiGlobalTransform,
            &InheritedVisibility,
            Option<&CalculatedClip>,
            &ComputedUiTargetCamera,
            &ComputedTextBlock,
            &TextColor,
            &TextLayoutInfo,
            Option<&EditableText>,
            Option<&TextCursorStyle>,
        )>,
    >,
    text_styles: Extract<Query<&TextColor>>,
    camera_map: Extract<UiCameraMap>,
) {
    let extracted_uinodes = extracted_uinodes.into_inner();
    let mut camera_mapper = camera_map.get_mapper();

    let mut glyphs = vec![];

    for (
        entity,
        uinode,
        stack_index,
        global_transform,
        inherited_visibility,
        maybe_clip,
        camera,
        computed_block,
        text_color,
        text_layout_info,
        editable_text,
        cursor_style,
    ) in extracted_uinodes
        .changed
        .iter()
        .flat_map(|main_entity| uinode_query.get(main_entity.entity()).ok())
    {
        // Skip if not visible or if size is set to zero (e.g. when a parent is set to `Display::None`)
        if !inherited_visibility.get() || uinode.is_empty() {
            continue;
        }

        let Some(extracted_camera_entity) = camera_mapper.map(camera) else {
            continue;
        };

        let transform = Affine2::from(*global_transform)
            * Affine2::from_translation(
                uinode.content_box().min
                    - editable_text.map_or(Vec2::ZERO, |text| text.viewport.offset),
            );

        let clip = calculate_text_scroll_clip(editable_text, maybe_clip, uinode, global_transform);

        let mut color = text_color.0.to_linear();

        let selected_text_color = cursor_style
            .and_then(|cursor_style| cursor_style.selected_text_color)
            .map(|selected_text_color| selected_text_color.to_linear());

        let mut current_section_index = 0;

        for (
            i,
            PositionedGlyph {
                position,
                atlas_info,
                section_index,
                ..
            },
        ) in text_layout_info.glyphs.iter().enumerate()
        {
            if current_section_index != *section_index
                && let Some(section_entity) = computed_block
                    .entities()
                    .get(*section_index as usize)
                    .map(|t| t.entity)
            {
                color = text_styles
                    .get(section_entity)
                    .map(|text_color| LinearRgba::from(text_color.0))
                    .unwrap_or_default();
                current_section_index = *section_index;
            }

            let color = if !atlas_info.is_alpha_mask {
                LinearRgba::WHITE
            } else if let Some(selected_text_color) = selected_text_color
                && text_layout_info
                    .selection_rects
                    .iter()
                    .any(|selection_rect| {
                        let glyph_rect = Rect::from_center_size(*position, atlas_info.rect.size());
                        selection_rect.contains(glyph_rect.min)
                            && selection_rect.contains(glyph_rect.max)
                    })
            {
                selected_text_color
            } else {
                color
            };

            glyphs.push(ExtractedGlyph {
                color,
                translation: *position,
                rect: atlas_info.rect,
            });

            if text_layout_info
                .glyphs
                .get(i + 1)
                .is_none_or(|info| info.atlas_info.texture != atlas_info.texture)
            {
                extracted_uinodes
                    .uinodes
                    .entry(entity.into())
                    .or_insert_with(|| (extracted_camera_entity, Default::default()))
                    .1
                    .insert(
                        commands.spawn_empty().id(),
                        ExtractedUiNode {
                            z_order: stack_index.0 as f32 + stack_z_offsets::TEXT,
                            image: atlas_info.texture,
                            clip: clip.clone(),
                            item: ExtractedUiItem::Glyphs {
                                glyphs: mem::take(&mut glyphs),
                            },
                            transform,
                        },
                    );
            }
        }
    }
}

pub fn extract_text_shadows(
    mut commands: Commands,
    extracted_uinodes: ResMut<ExtractedUiNodes>,
    uinode_query: Extract<
        Query<(
            Entity,
            &ComputedNode,
            &ComputedStackIndex,
            &UiGlobalTransform,
            &ComputedUiTargetCamera,
            &InheritedVisibility,
            Option<&CalculatedClip>,
            &TextLayoutInfo,
            &TextShadow,
            &ComputedTextBlock,
            Option<&EditableText>,
        )>,
    >,
    text_decoration_query: Extract<Query<(Has<Strikethrough>, Has<Underline>)>>,
    camera_map: Extract<UiCameraMap>,
) {
    let extracted_uinodes = extracted_uinodes.into_inner();
    let mut camera_mapper = camera_map.get_mapper();

    let mut glyphs = vec![];

    for (
        entity,
        uinode,
        stack_index,
        global_transform,
        target,
        inherited_visibility,
        maybe_clip,
        text_layout_info,
        shadow,
        computed_block,
        editable_text,
    ) in extracted_uinodes
        .changed
        .iter()
        .flat_map(|main_entity| uinode_query.get(main_entity.entity()).ok())
    {
        // Skip if not visible or if size is set to zero (e.g. when a parent is set to `Display::None`)
        if !inherited_visibility.get() || uinode.is_empty() {
            continue;
        }

        let Some(extracted_camera_entity) = camera_mapper.map(target) else {
            continue;
        };

        let node_transform = Affine2::from(*global_transform)
            * Affine2::from_translation(
                uinode.content_box().min + shadow.offset / uinode.inverse_scale_factor()
                    - editable_text.map_or(Vec2::ZERO, |text| text.viewport.offset),
            );

        let clip = calculate_text_scroll_clip(editable_text, maybe_clip, uinode, global_transform);

        for (
            i,
            PositionedGlyph {
                position,
                atlas_info,
                section_index,
                ..
            },
        ) in text_layout_info.glyphs.iter().enumerate()
        {
            glyphs.push(ExtractedGlyph {
                color: shadow.color.into(),
                translation: *position,
                rect: atlas_info.rect,
            });

            if text_layout_info.glyphs.get(i + 1).is_none_or(|info| {
                info.section_index != *section_index
                    || info.atlas_info.texture != atlas_info.texture
            }) {
                extracted_uinodes
                    .uinodes
                    .entry(entity.into())
                    .or_insert_with(|| (extracted_camera_entity, Default::default()))
                    .1
                    .insert(
                        commands.spawn_empty().id(),
                        ExtractedUiNode {
                            transform: node_transform,
                            z_order: stack_index.0 as f32 + stack_z_offsets::TEXT,
                            image: atlas_info.texture,
                            clip: clip.clone(),
                            item: ExtractedUiItem::Glyphs {
                                glyphs: mem::take(&mut glyphs),
                            },
                        },
                    );
            }
        }

        for run in text_layout_info.run_geometry.iter() {
            let Some(section_entity) = computed_block
                .entities()
                .get(run.section_index as usize)
                .map(|t| t.entity)
            else {
                continue;
            };
            let Ok((has_strikethrough, has_underline)) = text_decoration_query.get(section_entity)
            else {
                continue;
            };

            if has_strikethrough {
                extracted_uinodes
                    .uinodes
                    .entry(entity.into())
                    .or_insert_with(|| (extracted_camera_entity, Default::default()))
                    .1
                    .insert(
                        commands.spawn_empty().id(),
                        ExtractedUiNode {
                            z_order: stack_index.0 as f32 + stack_z_offsets::TEXT,
                            clip: clip.clone(),
                            image: AssetId::default(),
                            transform: node_transform
                                * Affine2::from_translation(run.strikethrough_position()),
                            item: ExtractedUiItem::Node {
                                color: shadow.color.into(),
                                rect: Rect {
                                    min: Vec2::ZERO,
                                    max: run.strikethrough_size(),
                                },
                                atlas_scaling: None,
                                flip_x: false,
                                flip_y: false,
                                border: BorderRect::ZERO,
                                border_radius: ResolvedBorderRadius::ZERO,
                                node_type: NodeType::Rect,
                            },
                        },
                    );
            }

            if has_underline {
                extracted_uinodes
                    .uinodes
                    .entry(entity.into())
                    .or_insert_with(|| (extracted_camera_entity, Default::default()))
                    .1
                    .insert(
                        commands.spawn_empty().id(),
                        ExtractedUiNode {
                            z_order: stack_index.0 as f32 + stack_z_offsets::TEXT,
                            clip: clip.clone(),
                            image: AssetId::default(),
                            transform: node_transform
                                * Affine2::from_translation(run.underline_position()),
                            item: ExtractedUiItem::Node {
                                color: shadow.color.into(),
                                rect: Rect {
                                    min: Vec2::ZERO,
                                    max: run.underline_size(),
                                },
                                atlas_scaling: None,
                                flip_x: false,
                                flip_y: false,
                                border: BorderRect::ZERO,
                                border_radius: ResolvedBorderRadius::ZERO,
                                node_type: NodeType::Rect,
                            },
                        },
                    );
            }
        }
    }
}

pub fn extract_text_decorations(
    mut commands: Commands,
    extracted_uinodes: ResMut<ExtractedUiNodes>,
    uinode_query: Extract<
        Query<(
            Entity,
            &ComputedNode,
            &ComputedStackIndex,
            &ComputedTextBlock,
            &UiGlobalTransform,
            &InheritedVisibility,
            Option<&CalculatedClip>,
            &ComputedUiTargetCamera,
            &TextLayoutInfo,
            Option<&EditableText>,
        )>,
    >,
    text_background_colors_query: Extract<
        Query<(
            AnyOf<(&TextBackgroundColor, &Strikethrough, &Underline)>,
            &TextColor,
            Option<&StrikethroughColor>,
            Option<&UnderlineColor>,
        )>,
    >,
    camera_map: Extract<UiCameraMap>,
) {
    let extracted_uinodes = extracted_uinodes.into_inner();
    let mut camera_mapper = camera_map.get_mapper();

    for (
        entity,
        uinode,
        stack_index,
        computed_block,
        global_transform,
        inherited_visibility,
        maybe_clip,
        camera,
        text_layout_info,
        editable_text,
    ) in extracted_uinodes
        .changed
        .iter()
        .flat_map(|main_entity| uinode_query.get(main_entity.entity()).ok())
    {
        // Skip if not visible or if size is set to zero (e.g. when a parent is set to `Display::None`)
        if !inherited_visibility.get() || uinode.is_empty() {
            continue;
        }

        let Some(extracted_camera_entity) = camera_mapper.map(camera) else {
            continue;
        };

        let transform = Affine2::from(global_transform)
            * Affine2::from_translation(
                uinode.content_box().min
                    - editable_text.map_or(Vec2::ZERO, |text| text.viewport.offset),
            );

        let clip = calculate_text_scroll_clip(editable_text, maybe_clip, uinode, global_transform);

        for run in text_layout_info.run_geometry.iter() {
            let Some(section_entity) = computed_block
                .entities()
                .get(run.section_index as usize)
                .map(|t| t.entity)
            else {
                continue;
            };
            let Ok((
                (text_background_color, maybe_strikethrough, maybe_underline),
                text_color,
                maybe_strikethrough_color,
                maybe_underline_color,
            )) = text_background_colors_query.get(section_entity)
            else {
                continue;
            };

            if let Some(text_background_color) = text_background_color {
                extracted_uinodes
                    .uinodes
                    .entry(entity.into())
                    .or_insert_with(|| (extracted_camera_entity, Default::default()))
                    .1
                    .insert(
                        commands.spawn_empty().id(),
                        ExtractedUiNode {
                            z_order: stack_index.0 as f32 + stack_z_offsets::TEXT,
                            clip: clip.clone(),
                            image: AssetId::default(),
                            transform: transform * Affine2::from_translation(run.bounds.center()),
                            item: ExtractedUiItem::Node {
                                color: text_background_color.0.to_linear(),
                                rect: Rect {
                                    min: Vec2::ZERO,
                                    max: run.bounds.size(),
                                },
                                atlas_scaling: None,
                                flip_x: false,
                                flip_y: false,
                                border: BorderRect::ZERO,
                                border_radius: ResolvedBorderRadius::ZERO,
                                node_type: NodeType::Rect,
                            },
                        },
                    );
            }

            if maybe_strikethrough.is_some() {
                let color = maybe_strikethrough_color
                    .map(|sc| sc.0)
                    .unwrap_or(text_color.0)
                    .to_linear();

                extracted_uinodes
                    .uinodes
                    .entry(entity.into())
                    .or_insert_with(|| (extracted_camera_entity, Default::default()))
                    .1
                    .insert(
                        commands.spawn_empty().id(),
                        ExtractedUiNode {
                            z_order: stack_index.0 as f32 + stack_z_offsets::TEXT_STRIKETHROUGH,
                            clip: clip.clone(),
                            image: AssetId::default(),
                            transform: transform
                                * Affine2::from_translation(run.strikethrough_position()),
                            item: ExtractedUiItem::Node {
                                color,
                                rect: Rect {
                                    min: Vec2::ZERO,
                                    max: run.strikethrough_size(),
                                },
                                atlas_scaling: None,
                                flip_x: false,
                                flip_y: false,
                                border: BorderRect::ZERO,
                                border_radius: ResolvedBorderRadius::ZERO,
                                node_type: NodeType::Rect,
                            },
                        },
                    );
            }

            if maybe_underline.is_some() {
                let color = maybe_underline_color
                    .map(|uc| uc.0)
                    .unwrap_or(text_color.0)
                    .to_linear();

                extracted_uinodes
                    .uinodes
                    .entry(entity.into())
                    .or_insert_with(|| (extracted_camera_entity, Default::default()))
                    .1
                    .insert(
                        commands.spawn_empty().id(),
                        ExtractedUiNode {
                            z_order: stack_index.0 as f32 + stack_z_offsets::TEXT_STRIKETHROUGH,
                            clip: clip.clone(),
                            image: AssetId::default(),
                            transform: transform
                                * Affine2::from_translation(run.underline_position()),
                            item: ExtractedUiItem::Node {
                                color,
                                rect: Rect {
                                    min: Vec2::ZERO,
                                    max: run.underline_size(),
                                },
                                atlas_scaling: None,
                                flip_x: false,
                                flip_y: false,
                                border: BorderRect::ZERO,
                                border_radius: ResolvedBorderRadius::ZERO,
                                node_type: NodeType::Rect,
                            },
                        },
                    );
            }
        }
    }
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Pod, Zeroable)]
pub(crate) struct UiVertex {
    pub position: [f32; 3],
    pub uv: [f32; 2],
    pub color: [f32; 4],
    /// Shader flags to determine how to render the UI node.
    /// See [`shader_flags`] for possible values.
    pub flags: u32,
    /// Border radius of the UI node.
    /// Ordering: top left, top right, bottom right, bottom left.
    pub radius: [[f32; 4]; 2],
    /// Border thickness of the UI node.
    /// Ordering: left, top, right, bottom.
    pub border: [f32; 4],
    /// Size of the UI node.
    pub size: [f32; 2],
    /// Position relative to the center of the UI node.
    pub point: [f32; 2],
}

/// Four vertices drawn as two triangles with [`QUAD_INDICES`], the unit a node's
/// slot in the vertex buffer is counted in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
#[repr(C)]
pub(crate) struct UiQuad([UiVertex; 4]);

#[derive(Resource)]
pub struct UiMeta {
    vertices: RawBufferVec<UiQuad>,
    indices: RawBufferVec<u32>,
    view_bind_group: Option<BindGroup>,
    /// The view uniform buffer `view_bind_group` binds.
    view_buffer: Option<BufferId>,
    batches: Vec<UiBatch>,
    vertex_uploads: UiVertexUploads,
}

impl Default for UiMeta {
    fn default() -> Self {
        Self {
            vertices: RawBufferVec::new(BufferUsages::VERTEX),
            indices: RawBufferVec::new(BufferUsages::INDEX),
            view_bind_group: None,
            view_buffer: None,
            batches: Vec::new(),
            vertex_uploads: UiVertexUploads::default(),
        }
    }
}

pub(crate) const QUAD_VERTEX_POSITIONS: [Vec2; 4] = [
    Vec2::new(-0.5, -0.5),
    Vec2::new(0.5, -0.5),
    Vec2::new(0.5, 0.5),
    Vec2::new(-0.5, 0.5),
];

/// The two triangles of a [`UiQuad`], as offsets from its first vertex.
pub(crate) const QUAD_INDICES: [u32; 6] = [0, 2, 3, 0, 1, 2];

#[derive(Debug, PartialEq)]
pub struct UiBatch {
    pub range: Range<u32>,
    pub image: AssetId<Image>,
}

/// The values here should match the values for the constants in `ui.wesl`
pub mod shader_flags {
    /// Texture should be ignored
    pub const UNTEXTURED: u32 = 0;
    /// Textured
    pub const TEXTURED: u32 = 1;
    /// Ordering: top left, top right, bottom right, bottom left.
    pub const CORNERS: [u32; 4] = [0, 2, 2 | 4, 4];
    pub const RADIAL: u32 = 16;
    pub const FILL_START: u32 = 32;
    pub const FILL_END: u32 = 64;
    pub const CONIC: u32 = 128;
    pub const BORDER_LEFT: u32 = 256;
    pub const BORDER_TOP: u32 = 512;
    pub const BORDER_RIGHT: u32 = 1024;
    pub const BORDER_BOTTOM: u32 = 2048;
    pub const BORDER_ALL: u32 = BORDER_LEFT + BORDER_TOP + BORDER_RIGHT + BORDER_BOTTOM;
    pub const INVERT: u32 = 4096;
}

/// The view and pipeline a UI camera's items are queued with, or `None` if the
/// camera has no phase to draw into this frame.
type UiCameraPhase = Option<(RetainedViewEntity, CachedRenderPipelineId)>;

/// The UI items kept in the views' [`TransparentUi`] phases from one frame to
/// the next.
///
/// `queue_uinodes` re-queues only the nodes extraction marked changed, so the
/// phases keep their order and the sort finds nothing to move.
/// `prepare_uinodes` keeps last frame's batches and indices while nothing they
/// were built from changed.
#[derive(Resource)]
pub struct RetainedUiPhase {
    /// Each UI camera's phase as it was when its items were queued, sorted by
    /// camera.
    cameras: Vec<(Entity, UiCameraPhase)>,
    /// The phase items each main-world node holds, and the view they are in.
    nodes: MainEntityHashMap<(RetainedViewEntity, Vec<Entity>)>,
    /// How many items this module holds in each view's phase.
    counts: HashMap<RetainedViewEntity, usize>,
    /// Whether the last prepare found items of other UI pipelines in a phase.
    /// Their transient items are removed with `swap_remove`, which moves the
    /// kept ones, so while they are present each frame is queued afresh.
    foreign_items: bool,
    /// Whether [`UiMeta`]'s batches and indices must be built again: set by
    /// any change to what they are built from, and cleared only by an index
    /// pass that placed each item.
    batches_stale: bool,
}

impl Default for RetainedUiPhase {
    fn default() -> Self {
        Self {
            cameras: Vec::new(),
            nodes: MainEntityHashMap::default(),
            counts: HashMap::default(),
            foreign_items: false,
            batches_stale: true,
        }
    }
}

impl RetainedUiPhase {
    /// Brings the phases up to date with this frame's extracted nodes. Returns
    /// how many phase items were added or removed.
    fn queue(
        &mut self,
        mut cameras: Vec<(Entity, UiCameraPhase)>,
        extracted_uinodes: &ExtractedUiNodes,
        phases: &mut ViewSortedRenderPhases<TransparentUi>,
        draw_function: DrawFunctionId,
    ) -> usize {
        cameras.sort_unstable_by_key(|(camera, _)| *camera);
        let mut requeue_all = self.foreign_items || cameras != self.cameras;
        if !requeue_all {
            // A phase made afresh, or emptied by anything else, no longer holds
            // what this module put there.
            for (view, count) in &self.counts {
                let held = phases.get(view).map_or(0, |phase| {
                    phase
                        .items
                        .values()
                        .filter(|item| item.draw_function == draw_function)
                        .count()
                });
                if held != *count {
                    requeue_all = true;
                    break;
                }
            }
        }
        self.cameras = cameras;

        let mut edits = 0;
        if requeue_all {
            for phase in phases.values_mut() {
                let before = phase.items.len();
                phase
                    .items
                    .retain(|_, item| item.draw_function != draw_function);
                edits += before - phase.items.len();
            }
            self.nodes.clear();
            self.counts.clear();
            for main_entity in extracted_uinodes.uinodes.keys() {
                edits += self.add_node(*main_entity, extracted_uinodes, phases, draw_function);
            }
        } else {
            let mut removed: HashMap<RetainedViewEntity, EntityHashSet> = HashMap::default();
            for main_entity in extracted_uinodes.changed.iter() {
                if let Some((view, render_entities)) = self.nodes.remove(main_entity) {
                    *self.counts.entry(view).or_default() -= render_entities.len();
                    removed.entry(view).or_default().extend(render_entities);
                }
            }
            for (view, render_entities) in &removed {
                if let Some(phase) = phases.get_mut(view) {
                    // `retain` keeps the order the other items were sorted in.
                    let before = phase.items.len();
                    phase
                        .items
                        .retain(|(render_entity, _), _| !render_entities.contains(render_entity));
                    edits += before - phase.items.len();
                }
            }
            for main_entity in extracted_uinodes.changed.iter() {
                edits += self.add_node(*main_entity, extracted_uinodes, phases, draw_function);
            }
        }
        if edits > 0 {
            self.batches_stale = true;
        }
        edits
    }

    /// Queues `main_entity`'s extracted items into its camera's phase, if it
    /// has items and the camera has a phase. Returns how many were queued.
    fn add_node(
        &mut self,
        main_entity: MainEntity,
        extracted_uinodes: &ExtractedUiNodes,
        phases: &mut ViewSortedRenderPhases<TransparentUi>,
        draw_function: DrawFunctionId,
    ) -> usize {
        let Some((camera, sub_uinodes)) = extracted_uinodes.uinodes.get(&main_entity) else {
            return 0;
        };
        if sub_uinodes.is_empty() {
            return 0;
        }
        let Some((view, pipeline)) = self
            .cameras
            .binary_search_by_key(camera, |(camera, _)| *camera)
            .ok()
            .and_then(|index| self.cameras[index].1)
        else {
            return 0;
        };
        let Some(phase) = phases.get_mut(&view) else {
            return 0;
        };
        let mut render_entities = Vec::with_capacity(sub_uinodes.len());
        for (render_entity, extracted_uinode) in sub_uinodes.iter() {
            phase.add_retained(TransparentUi {
                draw_function,
                pipeline,
                entity: (*render_entity, main_entity),
                sort_key: FloatOrd(extracted_uinode.z_order),
                // batch_range will be calculated in prepare_uinodes
                batch_range: 0..0,
                extra_index: PhaseItemExtraIndex::None,
                indexed: true,
                batch_index: None,
            });
            render_entities.push(*render_entity);
        }
        let queued = render_entities.len();
        *self.counts.entry(view).or_default() += queued;
        self.nodes.insert(main_entity, (view, render_entities));
        queued
    }

    /// Marks the batches stale if the vertex pass placed any node, or if a
    /// phase holds items of other UI pipelines.
    fn check_batches(&mut self, placed: bool, phases: &ViewSortedRenderPhases<TransparentUi>) {
        self.foreign_items = phases
            .iter()
            .any(|(view, phase)| phase.items.len() != self.counts.get(view).copied().unwrap_or(0));
        if placed || self.foreign_items {
            self.batches_stale = true;
        }
    }
}

pub fn queue_uinodes(
    extracted_uinodes: Res<ExtractedUiNodes>,
    ui_pipeline: Res<UiPipeline>,
    mut pipelines: ResMut<SpecializedRenderPipelines<UiPipeline>>,
    mut transparent_render_phases: ResMut<ViewSortedRenderPhases<TransparentUi>>,
    mut retained: ResMut<RetainedUiPhase>,
    render_views: Query<(Entity, &UiCameraView, Option<&UiAntiAlias>), With<ExtractedView>>,
    camera_views: Query<&ExtractedView>,
    pipeline_cache: Res<PipelineCache>,
    draw_functions: Res<DrawFunctions<TransparentUi>>,
) {
    let draw_function = draw_functions.read().id::<DrawUi>();
    let cameras = render_views
        .iter()
        .map(|(camera, default_camera_view, ui_anti_alias)| {
            let phase = camera_views
                .get(default_camera_view.0)
                .ok()
                .filter(|view| transparent_render_phases.contains_key(&view.retained_view_entity))
                .map(|view| {
                    let pipeline = pipelines.specialize(
                        &pipeline_cache,
                        &ui_pipeline,
                        UiPipelineKey {
                            target_format: view.target_format,
                            anti_alias: matches!(ui_anti_alias, None | Some(UiAntiAlias::On)),
                        },
                    );
                    (view.retained_view_entity, pipeline)
                });
            (camera, phase)
        })
        .collect();
    retained.queue(
        cameras,
        &extracted_uinodes,
        &mut transparent_render_phases,
        draw_function,
    );
}

#[derive(Resource, Default)]
pub struct ImageNodeBindGroups {
    pub values: HashMap<AssetId<Image>, BindGroup>,
}

/// Where an extracted UI item's quads sit in [`UiMeta`]'s vertex buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ItemVertices {
    /// First quad of this item in the vertex buffer.
    quad_start: u32,
    /// Number of quads generated. Zero if the item was culled.
    quads: u32,
}

/// The arena is rebuilt from scratch once it holds at least this many quads and
/// more than half of them sit unused in free lists.
const UI_ARENA_COMPACT_MIN_QUADS: u32 = 1 << 12;

/// A slot allocated by [`UiVertexArena`]: the item's quads and the
/// power-of-two number of quads reserved for it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ArenaSlot {
    item: ItemVertices,
    capacity_quads: u32,
}

/// A slotted sub-allocator for UI vertices.
///
/// Each extracted UI item keeps its quads in a slot of the vertex buffer from
/// one frame to the next, so a frame rebuilds and uploads only the quads of the
/// nodes that changed.
#[derive(Default)]
pub(crate) struct UiVertexArena {
    /// The slot of each live render entity.
    slots: EntityHashMap<ArenaSlot>,
    /// The render entities each main-world node owns.
    owners: MainEntityHashMap<Vec<Entity>>,
    /// Free slot starts, keyed by slot capacity in quads.
    free_lists: HashMap<u32, Vec<u32>>,
    /// One past the last quad ever allocated.
    top: u32,
    /// Quads sitting unused in the free lists.
    dead_quads: u32,
    /// Nodes holding an item whose image was not yet on the GPU. They are
    /// placed again on each frame until their images are ready.
    pending: MainEntityHashSet,
}

impl UiVertexArena {
    fn alloc(&mut self, quads: u32) -> (u32, u32) {
        let capacity_quads = quads.next_power_of_two();
        let start = match self.free_lists.get_mut(&capacity_quads).and_then(Vec::pop) {
            Some(start) => {
                self.dead_quads -= capacity_quads;
                start
            }
            None => {
                let start = self.top;
                self.top += capacity_quads;
                start
            }
        };
        (start, capacity_quads)
    }

    fn free(&mut self, render_entity: Entity) {
        if let Some(slot) = self.slots.remove(&render_entity)
            && slot.capacity_quads != 0
        {
            self.free_lists
                .entry(slot.capacity_quads)
                .or_default()
                .push(slot.item.quad_start);
            self.dead_quads += slot.capacity_quads;
        }
    }

    fn needs_compaction(&self) -> bool {
        self.top >= UI_ARENA_COMPACT_MIN_QUADS && self.dead_quads * 2 > self.top
    }

    fn reset(&mut self) {
        self.slots.clear();
        self.owners.clear();
        self.free_lists.clear();
        self.top = 0;
        self.dead_quads = 0;
        self.pending.clear();
    }

    /// Frees the slots of `main_entity`'s items and, if it still has any,
    /// generates them into fresh slots.
    fn place_node(
        &mut self,
        vertices: &mut Vec<UiQuad>,
        uploads: &mut UiVertexUploads,
        scratch: &mut Vec<UiVertex>,
        main_entity: MainEntity,
        extracted_uinodes: &ExtractedUiNodes,
        gpu_images: &RenderAssets<GpuImage>,
    ) {
        self.pending.remove(&main_entity);
        if let Some(old) = self.owners.remove(&main_entity) {
            for render_entity in old {
                self.free(render_entity);
            }
        }
        let Some((_, sub_uinodes)) = extracted_uinodes.uinodes.get(&main_entity) else {
            return;
        };
        let mut owned = Vec::with_capacity(sub_uinodes.len());
        for (render_entity, extracted) in sub_uinodes.iter() {
            if !self.place_item(
                vertices,
                uploads,
                scratch,
                *render_entity,
                extracted,
                gpu_images,
            ) {
                self.pending.insert(main_entity);
            }
            owned.push(*render_entity);
        }
        if !owned.is_empty() {
            self.owners.insert(main_entity, owned);
        }
    }

    /// Generates one item's quads into a slot. Returns false if the item's image
    /// is not on the GPU yet, in which case it holds no quads for now.
    fn place_item(
        &mut self,
        vertices: &mut Vec<UiQuad>,
        uploads: &mut UiVertexUploads,
        scratch: &mut Vec<UiVertex>,
        render_entity: Entity,
        extracted: &ExtractedUiNode,
        gpu_images: &RenderAssets<GpuImage>,
    ) -> bool {
        scratch.clear();
        let generated = generate_item_vertices(extracted, gpu_images, scratch);
        let quads = generated.unwrap_or(0);
        let slot = if quads == 0 {
            ArenaSlot {
                item: ItemVertices {
                    quad_start: 0,
                    quads: 0,
                },
                capacity_quads: 0,
            }
        } else {
            let (start, capacity_quads) = self.alloc(quads);
            let end = (start + capacity_quads) as usize;
            if vertices.len() < end {
                vertices.resize(end, UiQuad::default());
            }
            for (i, quad) in scratch.as_chunks::<4>().0.iter().enumerate() {
                vertices[start as usize + i] = UiQuad(*quad);
            }
            uploads.mark(start..start + quads);
            ArenaSlot {
                item: ItemVertices {
                    quad_start: start,
                    quads,
                },
                capacity_quads,
            }
        };
        self.slots.insert(render_entity, slot);
        generated.is_some()
    }

    /// Brings the arena up to date with this frame's extracted nodes: places the
    /// nodes in `to_place` again, or all of them if the arena needs rebuilding.
    /// Returns whether it rebuilt the arena.
    fn update(
        &mut self,
        vertices: &mut Vec<UiQuad>,
        uploads: &mut UiVertexUploads,
        scratch: &mut Vec<UiVertex>,
        extracted_uinodes: &ExtractedUiNodes,
        to_place: &MainEntityHashSet,
        gpu_images: &RenderAssets<GpuImage>,
    ) -> bool {
        if self.needs_compaction() || (self.top > 0 && vertices.is_empty()) {
            self.reset();
            vertices.clear();
            uploads.full = true;
            for main_entity in extracted_uinodes.uinodes.keys() {
                self.place_node(
                    vertices,
                    uploads,
                    scratch,
                    *main_entity,
                    extracted_uinodes,
                    gpu_images,
                );
            }
            true
        } else {
            for main_entity in to_place.iter() {
                self.place_node(
                    vertices,
                    uploads,
                    scratch,
                    *main_entity,
                    extracted_uinodes,
                    gpu_images,
                );
            }
            false
        }
    }
}

/// The parts of the vertex buffer that changed since the last upload.
#[derive(Default)]
pub(crate) struct UiVertexUploads {
    /// Quad ranges written since the last upload.
    dirty: Vec<Range<u32>>,
    /// Whether the whole buffer must be written.
    full: bool,
}

impl UiVertexUploads {
    fn mark(&mut self, quads: Range<u32>) {
        if !self.full {
            self.dirty.push(quads);
        }
    }

    /// Takes the quad ranges to write, sorted and merged, for a buffer of `len`
    /// quads.
    fn take_ranges(&mut self, len: u32) -> Vec<Range<u32>> {
        let mut dirty = mem::take(&mut self.dirty);
        if mem::take(&mut self.full) {
            let mut whole = Vec::new();
            if len > 0 {
                whole.push(0..len);
            }
            return whole;
        }
        dirty.sort_unstable_by_key(|range| range.start);
        let mut merged: Vec<Range<u32>> = Vec::with_capacity(dirty.len());
        for range in dirty {
            let range = range.start.min(len)..range.end.min(len);
            if range.is_empty() {
                continue;
            }
            match merged.last_mut() {
                Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
                _ => merged.push(range),
            }
        }
        merged
    }

    /// Writes what changed to the GPU, all of it if the buffer had to grow.
    fn write(
        &mut self,
        vertices: &mut RawBufferVec<UiQuad>,
        render_device: &RenderDevice,
        render_queue: &RenderQueue,
    ) {
        let len = vertices.len();
        if len > vertices.capacity() {
            // A new buffer starts empty, so it needs all of the data.
            vertices.reserve(len.next_power_of_two(), render_device);
            self.full = true;
        }
        for range in self.take_ranges(len as u32) {
            if let Err(error) =
                vertices.write_buffer_range(render_queue, range.start as usize..range.end as usize)
            {
                tracing::error!("Failed to write UI vertices: {error:?}");
            }
        }
    }
}

/// Builds the UI batches and their indices for the items in `phases`, and sets
/// each UI item's batch range and index. `image_ready` says whether an image
/// is on the GPU. Returns false if an item was left out because its image or
/// its slot was missing, so that the next frame builds them again.
fn build_ui_batches(
    phases: &mut ViewSortedRenderPhases<TransparentUi>,
    extracted_uinodes: &ExtractedUiNodes,
    slots: &EntityHashMap<ArenaSlot>,
    image_ready: impl Fn(AssetId<Image>) -> bool,
    indices: &mut Vec<u32>,
    batches: &mut Vec<UiBatch>,
) -> bool {
    indices.clear();
    batches.clear();
    let mut complete = true;

    for ui_phase in phases.values_mut() {
        let mut batch_item_index = 0;
        let mut batch_image_handle = None;

        for item_index in 0..ui_phase.items.len() {
            let item = &mut ui_phase.items[item_index];
            let Some(extracted_uinode) = extracted_uinodes
                .uinodes
                .get(&item.main_entity())
                .and_then(|(_, sub_uinodes)| sub_uinodes.get(&item.entity()))
            else {
                batch_image_handle = None;
                continue;
            };
            // Kept items still hold last frame's batch.
            item.batch_range = 0..0;
            item.batch_index = None;
            let Some(generated) = slots.get(&item.entity()).map(|slot| slot.item) else {
                complete = false;
                batch_image_handle = None;
                continue;
            };

            // Initialize the batch range to be zero-length initially.
            // We'll extend it as we accumulate items into this batch.
            item.batch_range = (item_index as u32)..(item_index as u32);

            let mut existing_batch = batches.last_mut();

            if batch_image_handle.is_none()
                || existing_batch.is_none()
                || (batch_image_handle != Some(AssetId::default())
                    && extracted_uinode.image != AssetId::default()
                    && batch_image_handle != Some(extracted_uinode.image))
            {
                if image_ready(extracted_uinode.image) {
                    batch_item_index = item_index;
                    batch_image_handle = Some(extracted_uinode.image);

                    item.batch_index = Some(batches.len() as u32);
                    batches.push(UiBatch {
                        range: indices.len() as u32..indices.len() as u32,
                        image: extracted_uinode.image,
                    });

                    existing_batch = batches.last_mut();
                } else {
                    complete = false;
                    continue;
                }
            } else if batch_image_handle == Some(AssetId::default())
                && extracted_uinode.image != AssetId::default()
            {
                if let Some(ref mut existing_batch) = existing_batch
                    && image_ready(extracted_uinode.image)
                {
                    batch_image_handle = Some(extracted_uinode.image);
                    existing_batch.image = extracted_uinode.image;
                } else {
                    complete = false;
                    continue;
                }
            }

            // Culled item
            if generated.quads == 0 {
                continue;
            }

            for quad in 0..generated.quads {
                let vertex_base = (generated.quad_start + quad) * 4;
                for &i in &QUAD_INDICES {
                    indices.push(vertex_base + i);
                }
            }

            existing_batch.unwrap().range.end = indices.len() as u32;
            ui_phase.items[batch_item_index].batch_range_mut().end += 1;
        }
    }
    complete
}

/// Panics if the kept batches, indices or items' batch ranges differ from what
/// an index pass builds now.
#[cfg(any(test, all(feature = "verify_kept_ui_batches", debug_assertions)))]
fn verify_kept_ui_batches(
    phases: &mut ViewSortedRenderPhases<TransparentUi>,
    extracted_uinodes: &ExtractedUiNodes,
    slots: &EntityHashMap<ArenaSlot>,
    image_ready: impl Fn(AssetId<Image>) -> bool,
    indices: &[u32],
    batches: &[UiBatch],
) {
    let kept_items: Vec<Vec<(Range<u32>, Option<u32>)>> = phases
        .values()
        .map(|phase| {
            phase
                .items
                .values()
                .map(|item| (item.batch_range.clone(), item.batch_index))
                .collect()
        })
        .collect();
    let mut fresh_indices = Vec::new();
    let mut fresh_batches = Vec::new();
    build_ui_batches(
        phases,
        extracted_uinodes,
        slots,
        image_ready,
        &mut fresh_indices,
        &mut fresh_batches,
    );
    let fresh_items: Vec<Vec<(Range<u32>, Option<u32>)>> = phases
        .values()
        .map(|phase| {
            phase
                .items
                .values()
                .map(|item| (item.batch_range.clone(), item.batch_index))
                .collect()
        })
        .collect();
    assert!(
        kept_items == fresh_items,
        "kept UI items hold stale batch ranges"
    );
    assert_eq!(batches, &fresh_batches[..], "kept UI batches are stale");
    assert!(indices == &fresh_indices[..], "kept UI indices are stale");
}

pub(crate) fn prepare_uinodes(
    render_device: Res<RenderDevice>,
    render_queue: Res<RenderQueue>,
    pipeline_cache: Res<PipelineCache>,
    mut ui_meta: ResMut<UiMeta>,
    extracted_uinodes: Res<ExtractedUiNodes>,
    view_uniforms: Res<ViewUniforms>,
    ui_pipeline: Res<UiPipeline>,
    mut image_bind_groups: ResMut<ImageNodeBindGroups>,
    gpu_images: Res<RenderAssets<GpuImage>>,
    mut phases: ResMut<ViewSortedRenderPhases<TransparentUi>>,
    mut retained: ResMut<RetainedUiPhase>,
    events: Res<SpriteAssetEvents>,
    mut arena: Local<UiVertexArena>,
    mut scratch: Local<Vec<UiVertex>>,
) {
    // If an image has changed, the GpuImage has (probably) changed
    let mut changed_images = HashSet::<AssetId<Image>>::default();
    for event in &events.images {
        match event {
            AssetEvent::Added { id } => {
                changed_images.insert(*id);
            }
            AssetEvent::Unused { .. } |
            // Images don't have dependencies
            AssetEvent::LoadedWithDependencies { .. } => {}
            AssetEvent::Modified { id } | AssetEvent::Removed { id } => {
                image_bind_groups.values.remove(id);
                changed_images.insert(*id);
            }
        };
    }

    // Vertex pass. This runs whether or not there is a view to draw to, since
    // `ExtractedUiNodes::changed` holds only this frame's changes.
    let mut to_place = extracted_uinodes.changed.clone();
    to_place.extend(arena.pending.iter().copied());
    if !changed_images.is_empty() {
        // An item's UVs depend on its image's size.
        for (main_entity, (_, sub_uinodes)) in extracted_uinodes.uinodes.iter() {
            if sub_uinodes
                .values()
                .any(|extracted| changed_images.contains(&extracted.image))
            {
                to_place.insert(*main_entity);
            }
        }
    }
    let ui_meta = ui_meta.as_mut();
    let rebuilt = arena.update(
        ui_meta.vertices.values_mut(),
        &mut ui_meta.vertex_uploads,
        &mut scratch,
        &extracted_uinodes,
        &to_place,
        &gpu_images,
    );
    #[cfg(all(feature = "verify_retained_vertices", debug_assertions))]
    verify_vertex_arena(
        &arena,
        ui_meta.vertices.values(),
        &extracted_uinodes,
        &gpu_images,
    );

    // The batches and indices depend on the phases' order, each item's image
    // and slot, and which images are on the GPU. A node whose image changed is
    // placed again above, so it is in `to_place` too.
    retained.check_batches(rebuilt || !to_place.is_empty(), &phases);

    let Some(view_buffer) = view_uniforms.uniforms.buffer() else {
        return;
    };
    if ui_meta.view_buffer != Some(view_buffer.id()) {
        let Some(view_binding) = view_uniforms.uniforms.binding() else {
            return;
        };
        ui_meta.view_bind_group = Some(render_device.create_bind_group(
            "ui_view_bind_group",
            &pipeline_cache.get_bind_group_layout(&ui_pipeline.view_layout),
            &BindGroupEntries::single(view_binding),
        ));
        ui_meta.view_buffer = Some(view_buffer.id());
    }

    let image_ready = |image| gpu_images.get(image).is_some();
    if retained.batches_stale {
        // Index pass
        let complete = build_ui_batches(
            &mut phases,
            &extracted_uinodes,
            &arena.slots,
            image_ready,
            ui_meta.indices.values_mut(),
            &mut ui_meta.batches,
        );
        retained.batches_stale = !complete;
        for batch in &ui_meta.batches {
            let Some(gpu_image) = gpu_images.get(batch.image) else {
                continue;
            };
            image_bind_groups
                .values
                .entry(batch.image)
                .or_insert_with(|| {
                    render_device.create_bind_group(
                        "ui_material_bind_group",
                        &pipeline_cache.get_bind_group_layout(&ui_pipeline.image_layout),
                        &BindGroupEntries::sequential((
                            &gpu_image.texture_view,
                            &gpu_image.sampler,
                        )),
                    )
                });
        }
        ui_meta.indices.write_buffer(&render_device, &render_queue);
    } else {
        #[cfg(all(feature = "verify_kept_ui_batches", debug_assertions))]
        verify_kept_ui_batches(
            &mut phases,
            &extracted_uinodes,
            &arena.slots,
            image_ready,
            ui_meta.indices.values(),
            &ui_meta.batches,
        );
    }

    ui_meta
        .vertex_uploads
        .write(&mut ui_meta.vertices, &render_device, &render_queue);
}

/// Panics if a slot's quads differ from what its item generates now.
#[cfg(any(test, all(feature = "verify_retained_vertices", debug_assertions)))]
fn verify_vertex_arena(
    arena: &UiVertexArena,
    vertices: &[UiQuad],
    extracted_uinodes: &ExtractedUiNodes,
    gpu_images: &RenderAssets<GpuImage>,
) {
    let mut scratch = Vec::new();
    for (main_entity, (_, sub_uinodes)) in extracted_uinodes.uinodes.iter() {
        for (render_entity, extracted) in sub_uinodes.iter() {
            scratch.clear();
            let quads = generate_item_vertices(extracted, gpu_images, &mut scratch).unwrap_or(0);
            let slot = arena.slots.get(render_entity).unwrap_or_else(|| {
                panic!("UI item {render_entity} of {main_entity:?} has no slot")
            });
            assert_eq!(
                slot.item.quads, quads,
                "UI item {render_entity} of {main_entity:?} holds a stale quad count"
            );
            let start = slot.item.quad_start as usize;
            let kept: &[UiVertex] = bytemuck::cast_slice(&vertices[start..start + quads as usize]);
            assert!(
                bytemuck::cast_slice::<_, u8>(kept) == bytemuck::cast_slice::<_, u8>(&scratch),
                "UI item {render_entity} of {main_entity:?} holds stale vertices"
            );
        }
    }
}

fn generate_item_vertices(
    extracted_uinode: &ExtractedUiNode,
    gpu_images: &RenderAssets<GpuImage>,
    scratch: &mut Vec<UiVertex>,
) -> Option<u32> {
    match &extracted_uinode.item {
        ExtractedUiItem::Node {
            atlas_scaling,
            flip_x,
            flip_y,
            border_radius,
            border,
            node_type,
            rect,
            color,
        } => {
            let mut flags = if extracted_uinode.image != AssetId::default() {
                shader_flags::TEXTURED
            } else {
                shader_flags::UNTEXTURED
            };

            let rect_size = rect.size();

            let transform = extracted_uinode.transform;

            // Specify the corners of the node
            let points = QUAD_VERTEX_POSITIONS.map(|pos| pos * rect_size);
            let positions = points.map(|pos| transform.transform_point2(pos));

            let uvs = if flags == shader_flags::UNTEXTURED {
                [Vec2::ZERO, Vec2::X, Vec2::ONE, Vec2::Y]
            } else {
                let mut uinode_rect = *rect;
                let image = gpu_images.get(extracted_uinode.image)?;
                // Rescale atlases. This is done here because we need texture data that might not be available in Extract.
                let atlas_extent = atlas_scaling
                    .map(|scaling| image.size_2d().as_vec2() * scaling)
                    .unwrap_or(uinode_rect.max);
                if *flip_x {
                    mem::swap(&mut uinode_rect.max.x, &mut uinode_rect.min.x);
                }
                if *flip_y {
                    mem::swap(&mut uinode_rect.max.y, &mut uinode_rect.min.y);
                }
                [
                    Vec2::new(uinode_rect.min.x, uinode_rect.min.y),
                    Vec2::new(uinode_rect.max.x, uinode_rect.min.y),
                    Vec2::new(uinode_rect.max.x, uinode_rect.max.y),
                    Vec2::new(uinode_rect.min.x, uinode_rect.max.y),
                ]
                .map(|pos| pos / atlas_extent)
            };

            let color = color.to_f32_array();
            match *node_type {
                NodeType::Border(border_flags) => {
                    flags |= border_flags;
                }
                NodeType::Inverted => {
                    flags |= INVERT;
                }
                _ => {}
            }

            let vertices = clip_polygon(
                extracted_uinode.clip.as_ref(),
                &[
                    (positions[0], (uvs[0], points[0])),
                    (positions[1], (uvs[1], points[1])),
                    (positions[2], (uvs[2], points[2])),
                    (positions[3], (uvs[3], points[3])),
                ],
                |a, b, t| (a.0.lerp(b.0, t), a.1.lerp(b.1, t)),
            );
            if vertices.is_empty() {
                return Some(0);
            }

            let quads = push_polygon_quads(scratch, &vertices, |position, (uv, point)| UiVertex {
                position: position.extend(0.).into(),
                uv: uv.into(),
                color,
                flags,
                radius: (*border_radius).into(),
                border: [
                    border.min_inset.x,
                    border.min_inset.y,
                    border.max_inset.x,
                    border.max_inset.y,
                ],
                size: rect_size.into(),
                point: point.into(),
            });
            Some(quads)
        }
        ExtractedUiItem::Glyphs { glyphs } => {
            let image = gpu_images.get(extracted_uinode.image)?;

            let atlas_extent = image.size_2d().as_vec2();
            let mut quads = 0;

            for glyph in glyphs {
                let color = glyph.color.to_f32_array();
                let glyph_rect = glyph.rect;
                let rect_size = glyph_rect.size();

                // Specify the corners of the glyph
                let positions = QUAD_VERTEX_POSITIONS.map(|pos| {
                    extracted_uinode
                        .transform
                        .transform_point2(glyph.translation + pos * glyph_rect.size())
                });

                let vertices = clip_polygon(
                    extracted_uinode.clip.as_ref(),
                    &[
                        (
                            positions[0],
                            Vec2::new(glyph_rect.min.x, glyph_rect.min.y) / atlas_extent,
                        ),
                        (
                            positions[1],
                            Vec2::new(glyph_rect.max.x, glyph_rect.min.y) / atlas_extent,
                        ),
                        (
                            positions[2],
                            Vec2::new(glyph_rect.max.x, glyph_rect.max.y) / atlas_extent,
                        ),
                        (
                            positions[3],
                            Vec2::new(glyph_rect.min.x, glyph_rect.max.y) / atlas_extent,
                        ),
                    ],
                    Vec2::lerp,
                );
                if vertices.is_empty() {
                    continue;
                }

                quads += push_polygon_quads(scratch, &vertices, |position, uv| UiVertex {
                    position: position.extend(0.).into(),
                    uv: uv.into(),
                    color,
                    flags: shader_flags::TEXTURED,
                    radius: [[0.0; 4]; 2],
                    border: [0.0; 4],
                    size: rect_size.into(),
                    point: [0.0; 2],
                });
            }
            Some(quads)
        }
    }
}

/// Pushes a convex polygon from `clip_polygon` as quads indexed by `QUAD_INDICES`.
/// Each quad `(v0, v[i], v[i + 1], v[i + 2])` covers two triangles of the polygon's fan.
/// With an odd triangle count, the last quad repeats its final vertex (a degenerate triangle).
fn push_polygon_quads<T: Copy>(
    scratch: &mut Vec<UiVertex>,
    polygon: &[(Vec2, T)],
    vertex: impl Fn(Vec2, T) -> UiVertex,
) -> u32 {
    let last = polygon.len() - 1;
    let mut quads = 0;
    let mut i = 1;
    while i < last {
        for j in [0, i, i + 1, (i + 2).min(last)] {
            let (position, attributes) = polygon[j];
            scratch.push(vertex(position, attributes));
        }
        quads += 1;
        i += 2;
    }
    quads
}

#[cfg(test)]
mod kept_batch_tests {
    use super::*;

    const DRAW: DrawFunctionId = DrawFunctionId(0);

    fn view() -> RetainedViewEntity {
        RetainedViewEntity::new(
            MainEntity::from(Entity::from_raw_u32(1).unwrap()),
            None,
            UI_CAMERA_SUBVIEW,
        )
    }

    fn cameras() -> Vec<(Entity, UiCameraPhase)> {
        vec![(
            Entity::PLACEHOLDER,
            Some((view(), CachedRenderPipelineId::INVALID)),
        )]
    }

    fn node(x: f32, z_order: f32) -> ExtractedUiNode {
        ExtractedUiNode {
            z_order,
            image: AssetId::default(),
            clip: None,
            item: ExtractedUiItem::Node {
                color: LinearRgba::WHITE,
                rect: Rect {
                    min: Vec2::ZERO,
                    max: Vec2::new(10., 10.),
                },
                atlas_scaling: None,
                flip_x: false,
                flip_y: false,
                border_radius: ResolvedBorderRadius::ZERO,
                border: BorderRect::ZERO,
                node_type: NodeType::Rect,
            },
            transform: Affine2::from_translation(Vec2::new(x, 0.)),
        }
    }

    fn not_ready_image() -> AssetId<Image> {
        AssetId::Uuid {
            uuid: bevy_asset::uuid::Uuid::from_u128(0x5eed),
        }
    }

    fn ready(image: AssetId<Image>) -> bool {
        image == AssetId::default()
    }

    /// Each phase item's key and batch, in order.
    type Items = Vec<((Entity, MainEntity), Range<u32>, Option<u32>)>;

    fn items(phases: &ViewSortedRenderPhases<TransparentUi>) -> Items {
        phases[&view()]
            .items
            .iter()
            .map(|(key, item)| (*key, item.batch_range.clone(), item.batch_index))
            .collect()
    }

    struct Ui {
        arena: UiVertexArena,
        vertices: Vec<UiQuad>,
        uploads: UiVertexUploads,
        scratch: Vec<UiVertex>,
        extracted: ExtractedUiNodes,
        gpu_images: RenderAssets<GpuImage>,
        phases: ViewSortedRenderPhases<TransparentUi>,
        retained: RetainedUiPhase,
        indices: Vec<u32>,
        batches: Vec<UiBatch>,
        next_entity: u32,
    }

    /// What one frame did.
    #[derive(Debug, PartialEq)]
    struct Frame {
        /// Phase items added or removed.
        queued: usize,
        /// Whether the index pass ran.
        built: bool,
    }

    impl Ui {
        fn new() -> Self {
            Self {
                arena: UiVertexArena::default(),
                vertices: Vec::new(),
                uploads: UiVertexUploads::default(),
                scratch: Vec::new(),
                extracted: ExtractedUiNodes::default(),
                gpu_images: RenderAssets::default(),
                phases: ViewSortedRenderPhases::default(),
                retained: RetainedUiPhase::default(),
                indices: Vec::new(),
                batches: Vec::new(),
                next_entity: 1000,
            }
        }

        fn extract(&mut self, main: u32, items: Vec<ExtractedUiNode>) {
            let main = MainEntity::from(Entity::from_raw_u32(main).unwrap());
            let mut sub = EntityIndexMap::default();
            for item in items {
                self.next_entity += 1;
                sub.insert(Entity::from_raw_u32(self.next_entity).unwrap(), item);
            }
            self.extracted
                .uinodes
                .insert(main, (Entity::PLACEHOLDER, sub));
            self.extracted.changed.insert(main);
        }

        fn remove(&mut self, main: u32) {
            let main = MainEntity::from(Entity::from_raw_u32(main).unwrap());
            self.extracted.uinodes.remove(&main);
            self.extracted.changed.insert(main);
        }

        /// Runs one frame's queue, sort and prepare, as the render schedule
        /// does, then checks the result against a fresh build.
        fn frame(&mut self) -> Frame {
            self.phases.prepare_for_new_frame(view());
            let queued = self
                .retained
                .queue(cameras(), &self.extracted, &mut self.phases, DRAW);
            for phase in self.phases.values_mut() {
                phase.sort();
            }

            let mut to_place = self.extracted.changed.clone();
            to_place.extend(self.arena.pending.iter().copied());
            let rebuilt = self.arena.update(
                &mut self.vertices,
                &mut self.uploads,
                &mut self.scratch,
                &self.extracted,
                &to_place,
                &self.gpu_images,
            );
            self.retained
                .check_batches(rebuilt || !to_place.is_empty(), &self.phases);
            let built = self.retained.batches_stale;
            if built {
                let complete = build_ui_batches(
                    &mut self.phases,
                    &self.extracted,
                    &self.arena.slots,
                    ready,
                    &mut self.indices,
                    &mut self.batches,
                );
                self.retained.batches_stale = !complete;
            } else {
                verify_kept_ui_batches(
                    &mut self.phases,
                    &self.extracted,
                    &self.arena.slots,
                    ready,
                    &self.indices,
                    &self.batches,
                );
            }
            self.extracted.changed.clear();
            self.compare_with_a_fresh_build();
            Frame { queued, built }
        }

        /// Panics unless the kept phase, batches and indices match those of a
        /// frame queued and built from nothing.
        fn compare_with_a_fresh_build(&self) {
            let mut phases = ViewSortedRenderPhases::default();
            phases.prepare_for_new_frame(view());
            let mut retained = RetainedUiPhase::default();
            retained.queue(cameras(), &self.extracted, &mut phases, DRAW);
            for phase in phases.values_mut() {
                phase.sort();
            }
            let mut indices = Vec::new();
            let mut batches = Vec::new();
            build_ui_batches(
                &mut phases,
                &self.extracted,
                &self.arena.slots,
                ready,
                &mut indices,
                &mut batches,
            );
            assert_eq!(items(&self.phases), items(&phases));
            assert_eq!(self.batches, batches);
            assert_eq!(self.indices, indices);
        }
    }

    #[test]
    fn a_still_frame_requeues_nothing_and_keeps_its_batches() {
        let mut ui = Ui::new();
        ui.extract(1, vec![node(0., 1.)]);
        ui.extract(2, vec![node(20., 2.), node(30., 2.5)]);
        assert_eq!(
            ui.frame(),
            Frame {
                queued: 3,
                built: true
            }
        );

        for _ in 0..3 {
            assert_eq!(
                ui.frame(),
                Frame {
                    queued: 0,
                    built: false
                }
            );
        }
    }

    #[test]
    fn a_changed_node_requeues_only_its_items_and_rebuilds() {
        let mut ui = Ui::new();
        for (main, x) in [(1, 0.), (2, 20.), (3, 40.)] {
            ui.extract(main, vec![node(x, main as f32)]);
        }
        ui.frame();

        ui.extract(2, vec![node(25., 2.)]);
        assert_eq!(
            ui.frame(),
            Frame {
                queued: 2,
                built: true
            }
        );
        assert_eq!(
            ui.frame(),
            Frame {
                queued: 0,
                built: false
            }
        );
    }

    #[test]
    fn scripted_edits_keep_what_a_fresh_build_would_make() {
        let mut ui = Ui::new();
        for (main, x) in [(1, 0.), (2, 20.), (3, 40.), (4, 60.)] {
            ui.extract(main, vec![node(x, main as f32)]);
        }
        ui.frame();

        // Spawn a node with several items.
        ui.extract(5, vec![node(80., 5.), node(85., 5.1), node(90., 5.2)]);
        ui.frame();
        ui.frame();

        // Despawn one.
        ui.remove(2);
        ui.frame();

        // Move a node to the bottom of the stack.
        ui.extract(4, vec![node(60., 0.5)]);
        ui.frame();

        // Change a node's item count, as edited text does.
        ui.extract(5, vec![node(80., 5.), node(85., 5.1)]);
        ui.frame();

        // Swap an image for one that is not on the GPU yet: the batches are
        // built again on each frame until it is.
        let mut textured = node(0., 1.);
        textured.image = not_ready_image();
        ui.extract(1, vec![textured]);
        ui.frame();
        assert!(ui.frame().built, "waiting on an image");
        ui.extract(1, vec![node(0., 1.)]);
        ui.frame();
        assert!(!ui.frame().built);
    }

    #[test]
    fn a_new_camera_phase_requeues_each_node() {
        let mut ui = Ui::new();
        ui.extract(1, vec![node(0., 1.)]);
        ui.extract(2, vec![node(20., 2.)]);
        ui.frame();

        // A phase made afresh, as after the camera was inactive for a frame.
        ui.phases.remove(&view());
        assert_eq!(
            ui.frame(),
            Frame {
                queued: 2,
                built: true
            }
        );
        assert!(!ui.frame().built);
    }
}

#[cfg(test)]
mod retained_vertex_tests {
    use super::*;

    fn node(color: LinearRgba, x: f32) -> ExtractedUiNode {
        ExtractedUiNode {
            z_order: 0.,
            image: AssetId::default(),
            clip: None,
            item: ExtractedUiItem::Node {
                color,
                rect: Rect {
                    min: Vec2::ZERO,
                    max: Vec2::new(10., 10.),
                },
                atlas_scaling: None,
                flip_x: false,
                flip_y: false,
                border_radius: ResolvedBorderRadius::ZERO,
                border: BorderRect::ZERO,
                node_type: NodeType::Rect,
            },
            transform: Affine2::from_translation(Vec2::new(x, 0.)),
        }
    }

    struct Ui {
        arena: UiVertexArena,
        vertices: Vec<UiQuad>,
        uploads: UiVertexUploads,
        scratch: Vec<UiVertex>,
        extracted: ExtractedUiNodes,
        gpu_images: RenderAssets<GpuImage>,
        next_entity: u32,
    }

    impl Ui {
        fn new() -> Self {
            Self {
                arena: UiVertexArena::default(),
                vertices: Vec::new(),
                uploads: UiVertexUploads::default(),
                scratch: Vec::new(),
                extracted: ExtractedUiNodes::default(),
                gpu_images: RenderAssets::default(),
                next_entity: 1000,
            }
        }

        /// Replaces `main`'s extracted items, as extraction does for a changed node.
        fn extract(&mut self, main: u32, items: Vec<ExtractedUiNode>) {
            let main = MainEntity::from(Entity::from_raw_u32(main).unwrap());
            let mut sub = EntityIndexMap::default();
            for item in items {
                self.next_entity += 1;
                sub.insert(Entity::from_raw_u32(self.next_entity).unwrap(), item);
            }
            self.extracted
                .uinodes
                .insert(main, (Entity::PLACEHOLDER, sub));
            self.extracted.changed.insert(main);
        }

        fn remove(&mut self, main: u32) {
            let main = MainEntity::from(Entity::from_raw_u32(main).unwrap());
            self.extracted.uinodes.remove(&main);
            self.extracted.changed.insert(main);
        }

        /// Runs one frame's vertex pass and returns the quad ranges it uploads.
        fn frame(&mut self) -> Vec<Range<u32>> {
            let to_place = mem::take(&mut self.extracted.changed);
            self.extracted.changed = to_place.clone();
            self.arena.update(
                &mut self.vertices,
                &mut self.uploads,
                &mut self.scratch,
                &self.extracted,
                &to_place,
                &self.gpu_images,
            );
            verify_vertex_arena(
                &self.arena,
                &self.vertices,
                &self.extracted,
                &self.gpu_images,
            );
            self.extracted.changed.clear();
            self.uploads.take_ranges(self.vertices.len() as u32)
        }

        fn slot_of(&self, main: u32) -> Range<u32> {
            let main = MainEntity::from(Entity::from_raw_u32(main).unwrap());
            let render = self.arena.owners[&main][0];
            let item = self.arena.slots[&render].item;
            item.quad_start..item.quad_start + item.quads
        }
    }

    #[test]
    fn a_still_frame_uploads_no_vertices() {
        let mut ui = Ui::new();
        ui.extract(1, vec![node(LinearRgba::RED, 0.)]);
        ui.extract(2, vec![node(LinearRgba::GREEN, 20.)]);
        assert!(!ui.frame().is_empty());

        assert_eq!(ui.frame(), Vec::<Range<u32>>::new());
        assert_eq!(ui.frame(), Vec::<Range<u32>>::new());
    }

    #[test]
    fn a_changed_node_rewrites_only_its_own_slot() {
        let mut ui = Ui::new();
        for (main, x) in [(1, 0.), (2, 20.), (3, 40.)] {
            ui.extract(main, vec![node(LinearRgba::RED, x)]);
        }
        ui.frame();
        let before = ui.slot_of(2);

        ui.extract(2, vec![node(LinearRgba::BLUE, 20.)]);
        let uploaded = ui.frame();

        assert_eq!(uploaded, vec![ui.slot_of(2)]);
        assert_eq!(ui.slot_of(2), before, "the node reuses the slot it freed");
    }

    #[test]
    fn removed_and_added_nodes_keep_the_others_in_place() {
        let mut ui = Ui::new();
        for (main, x) in [(1, 0.), (2, 20.), (3, 40.)] {
            ui.extract(main, vec![node(LinearRgba::RED, x)]);
        }
        ui.frame();
        let first = ui.slot_of(1);
        let third = ui.slot_of(3);

        ui.remove(2);
        ui.extract(
            4,
            vec![node(LinearRgba::GREEN, 60.), node(LinearRgba::BLUE, 80.)],
        );
        let uploaded = ui.frame();

        assert_eq!(ui.slot_of(1), first);
        assert_eq!(ui.slot_of(3), third);
        let fourth = ui.slot_of(4);
        assert!(uploaded.iter().all(|range| range.start >= fourth.start));
    }

    #[test]
    fn a_node_whose_image_is_not_ready_stays_pending() {
        let mut ui = Ui::new();
        let mut textured = node(LinearRgba::WHITE, 0.);
        textured.image = AssetId::Uuid {
            uuid: bevy_asset::uuid::Uuid::from_u128(0x5eed),
        };
        ui.extract(1, vec![textured]);
        ui.frame();

        let main = MainEntity::from(Entity::from_raw_u32(1).unwrap());
        assert!(ui.arena.pending.contains(&main));
        assert_eq!(ui.slot_of(1), 0..0);

        ui.frame();
        assert!(
            ui.arena.pending.contains(&main),
            "still waiting on its image"
        );
    }

    #[test]
    fn quads_cover_the_same_triangles_as_a_fan() {
        for sides in 3..=8 {
            let polygon: Vec<(Vec2, ())> = (0..sides)
                .map(|i| (Vec2::from_angle(i as f32).rotate(Vec2::X), ()))
                .collect();
            let mut scratch = Vec::new();
            let quads = push_polygon_quads(&mut scratch, &polygon, |position, ()| UiVertex {
                position: position.extend(0.).into(),
                ..UiVertex::default()
            });

            let mut from_quads: Vec<[[u32; 3]; 3]> = Vec::new();
            for quad in 0..quads as usize {
                for triangle in QUAD_INDICES.chunks(3) {
                    let corners = triangle
                        .iter()
                        .map(|&i| scratch[quad * 4 + i as usize].position.map(f32::to_bits));
                    let corners: Vec<[u32; 3]> = corners.collect();
                    if corners[0] != corners[1]
                        && corners[1] != corners[2]
                        && corners[0] != corners[2]
                    {
                        let mut corners: [[u32; 3]; 3] = corners.try_into().unwrap();
                        corners.sort();
                        from_quads.push(corners);
                    }
                }
            }
            let mut fan: Vec<[[u32; 3]; 3]> = (1..sides - 1)
                .map(|i| {
                    let mut corners =
                        [0, i, i + 1].map(|j| polygon[j].0.extend(0.).to_array().map(f32::to_bits));
                    corners.sort();
                    corners
                })
                .collect();
            from_quads.sort();
            fan.sort();
            assert_eq!(from_quads, fan, "{sides} sides");
        }
    }
}
