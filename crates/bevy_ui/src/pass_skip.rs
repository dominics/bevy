//! Lets the layout, stack and clipping passes return early on a frame where
//! none of their inputs changed since they last ran.
//!
//! Each pass decides from its own parameters: the change ticks of the
//! components and resources it reads, the change ticks of the outputs it
//! writes (another system may have written them since), and a fingerprint of
//! which entities its queries match, which catches what has no change tick: a
//! removed component, a despawned entity, or an entity hidden by a default
//! query filter such as `Disabled`. Run on such a frame, the pass would write
//! nothing, so returning early leaves the same state.
//!
//! With the `verify_skipped_passes` feature, in a build with debug assertions,
//! a frame that could be skipped runs the pass anyway and panics if it changes
//! any output.

#[cfg(feature = "ghost_nodes")]
use crate::experimental::GhostNode;
use crate::Node;
use bevy_ecs::reflect::ReflectResource;
use bevy_ecs::{
    entity::Entity,
    hierarchy::Children,
    query::{Changed, With},
    resource::Resource,
    system::Query,
};
use bevy_platform::hash::FixedHasher;
use bevy_reflect::{std_traits::ReflectDefault, Reflect};
use core::hash::{BuildHasher, Hasher};

/// UI nodes, and ghost nodes with that feature, whose children changed.
#[cfg(not(feature = "ghost_nodes"))]
pub(crate) type ChangedUiChildren<'w, 's> = Query<'w, 's, (), (Changed<Children>, With<Node>)>;
#[cfg(feature = "ghost_nodes")]
pub(crate) type ChangedUiChildren<'w, 's> = Query<
    'w,
    's,
    (),
    (
        Changed<Children>,
        bevy_ecs::query::Or<(With<Node>, With<GhostNode>)>,
    ),
>;

/// Counts how often the UI's layout, stack and clipping passes ran and how
/// often they returned early because none of their inputs changed, and can
/// make them run on each frame.
#[derive(Resource, Debug, Default, Clone, Reflect)]
#[reflect(Resource, Default, Debug, Clone)]
pub struct UiPassSkips {
    /// Run the passes on each frame, whether or not their inputs changed.
    pub always_run: bool,
    /// [`ui_layout_system`](crate::ui_layout_system).
    pub layout: PassCounts,
    /// The stack pass, `ui_stack_system`.
    pub stack: PassCounts,
    /// [`update_clipping_system`](crate::update::update_clipping_system).
    pub clipping: PassCounts,
}

/// How often one pass ran and how often it returned early.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Reflect)]
#[reflect(Default, Debug, Clone, PartialEq)]
pub struct PassCounts {
    /// Frames on which the pass did its work.
    pub runs: u64,
    /// Frames on which it returned early.
    pub skips: u64,
}

impl UiPassSkips {
    /// Whether a pass should return early, given whether its inputs changed,
    /// and counts the outcome in `counts`.
    pub(crate) fn decide(
        skips: Option<&mut Self>,
        counts: fn(&mut Self) -> &mut PassCounts,
        inputs_changed: bool,
    ) -> bool {
        let always_run = skips.as_ref().is_some_and(|skips| skips.always_run);
        let skip = !inputs_changed && !always_run;
        if let Some(skips) = skips {
            let counts = counts(skips);
            if skip {
                counts.skips += 1;
            } else {
                counts.runs += 1;
            }
        }
        skip
    }
}

/// A fingerprint of the entities a pass's queries match, in the order it
/// iterates them, and of which optional components each one has.
pub(crate) struct Membership(<FixedHasher as BuildHasher>::Hasher);

impl Default for Membership {
    fn default() -> Self {
        Self(FixedHasher.build_hasher())
    }
}

impl Membership {
    /// Adds one matched entity and the presence of its optional components.
    pub(crate) fn add(&mut self, entity: Entity, present: &[bool]) {
        self.0.write_u64(entity.to_bits());
        let mut bits = 0u8;
        for (i, has) in present.iter().enumerate() {
            bits |= u8::from(*has) << i;
        }
        self.0.write_u8(bits);
    }

    /// Marks the end of one query's entities, so the same entity moving from
    /// one query to the next changes the fingerprint.
    pub(crate) fn next_query(&mut self) {
        self.0.write_u64(u64::MAX);
    }

    /// Stores the fingerprint in `last` and says whether it differs from the
    /// one stored there before.
    pub(crate) fn changed_since(self, last: &mut Option<u64>) -> bool {
        let now = self.0.finish();
        let changed = *last != Some(now);
        *last = Some(now);
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::{PassCounts, UiPassSkips};
    use crate::sync_font_size_to_em_size;
    use crate::{
        prelude::*, stack::ui_stack_system, ui_layout_system, update::propagate_ui_target_cameras,
        update::update_clipping_system, CalculatedClip, ComputedStackIndex,
        ComputedUiRenderTargetInfo, ComputedUiTargetCamera, ContentSize, OverrideClip, UiStack,
        UiSurface, UiTargetCamera,
    };
    use bevy_app::{App, HierarchyPropagatePlugin, PostUpdate, PropagateSet, TaskPoolPlugin};
    use bevy_camera::{Camera, Camera2d, ComputedCameraValues, RenderTargetInfo, Viewport};
    use bevy_ecs::{entity_disabling::Disabled, prelude::*, query::Allow};
    use bevy_math::{UVec2, Vec2};
    use bevy_utils::prelude::default;

    fn app(always_run: bool) -> App {
        let mut app = App::new();
        app.add_plugins(TaskPoolPlugin::default());
        app.add_plugins(HierarchyPropagatePlugin::<ComputedUiTargetCamera>::new(
            PostUpdate,
        ));
        app.add_plugins(HierarchyPropagatePlugin::<ComputedUiRenderTargetInfo>::new(
            PostUpdate,
        ));
        app.init_resource::<UiScale>();
        app.init_resource::<UiSurface>();
        app.init_resource::<UiStack>();
        app.insert_resource(UiPassSkips {
            always_run,
            ..default()
        });
        app.init_resource::<bevy_text::TextPipeline>();
        app.init_resource::<bevy_text::FontCx>();
        app.init_resource::<RemSize>();
        app.init_resource::<bevy_text::ScaleCx>();
        app.add_systems(
            PostUpdate,
            (
                ApplyDeferred,
                propagate_ui_target_cameras,
                sync_font_size_to_em_size,
                ui_layout_system,
                ui_stack_system,
                update_clipping_system,
            )
                .chain(),
        );
        app.configure_sets(
            PostUpdate,
            PropagateSet::<ComputedUiTargetCamera>::default()
                .after(propagate_ui_target_cameras)
                .before(ui_layout_system),
        );
        app.configure_sets(
            PostUpdate,
            PropagateSet::<ComputedUiRenderTargetInfo>::default()
                .after(propagate_ui_target_cameras)
                .before(ui_layout_system),
        );
        app.world_mut().spawn(camera(UVec2::new(1000, 100), 1.0));
        app
    }

    fn camera(size: UVec2, scale_factor: f32) -> (Camera2d, Camera) {
        (
            Camera2d,
            Camera {
                computed: ComputedCameraValues {
                    target_info: Some(RenderTargetInfo {
                        physical_size: size,
                        scale_factor,
                    }),
                    ..default()
                },
                viewport: Some(Viewport {
                    physical_size: size,
                    ..default()
                }),
                ..default()
            },
        )
    }

    /// The same script played on an app whose passes skip and on one whose
    /// passes always run.
    struct Pair {
        skipping: App,
        reference: App,
    }

    #[derive(Debug, PartialEq)]
    struct Counts {
        layout: PassCounts,
        stack: PassCounts,
        clipping: PassCounts,
    }

    impl Pair {
        fn new() -> Self {
            Self {
                skipping: app(false),
                reference: app(true),
            }
        }

        /// Applies `change` to both worlds. Spawning the same entities in the
        /// same order gives them the same ids in both.
        fn change<R: PartialEq + core::fmt::Debug>(
            &mut self,
            change: impl Fn(&mut World) -> R,
        ) -> R {
            let a = change(self.skipping.world_mut());
            let b = change(self.reference.world_mut());
            assert_eq!(a, b);
            a
        }

        /// Runs one frame on both and returns how many of the skipping app's
        /// passes ran: layout, stack, clipping.
        fn frame(&mut self) -> (u64, u64, u64) {
            let before = self.counts();
            self.skipping.update();
            self.reference.update();
            assert_eq!(outputs(&mut self.skipping), outputs(&mut self.reference));
            let after = self.counts();
            (
                after.layout.runs - before.layout.runs,
                after.stack.runs - before.stack.runs,
                after.clipping.runs - before.clipping.runs,
            )
        }

        /// Runs frames until no pass runs, which takes a frame or two after a
        /// change, as clipping's own `Commands` land.
        fn settle(&mut self) {
            for _ in 0..4 {
                if self.frame() == (0, 0, 0) {
                    return;
                }
            }
            panic!("the passes still run after four frames with no change");
        }

        fn counts(&self) -> Counts {
            let skips = self.skipping.world().resource::<UiPassSkips>();
            Counts {
                layout: skips.layout,
                stack: skips.stack,
                clipping: skips.clipping,
            }
        }
    }

    type Outputs = (
        Vec<(
            Entity,
            ComputedNode,
            UiGlobalTransform,
            Option<CalculatedClip>,
            u32,
        )>,
        Vec<Entity>,
        Vec<core::ops::Range<usize>>,
    );

    fn outputs(app: &mut App) -> Outputs {
        let world = app.world_mut();
        let mut nodes = world
            .query_filtered::<(
                Entity,
                &ComputedNode,
                &UiGlobalTransform,
                Option<&CalculatedClip>,
                &ComputedStackIndex,
            ), Allow<Disabled>>()
            .iter(world)
            .map(|(e, n, t, c, i)| (e, *n, *t, c.cloned(), i.0))
            .collect::<Vec<_>>();
        nodes.sort_by_key(|n| n.0);
        let stack = world.resource::<UiStack>();
        (nodes, stack.uinodes.clone(), stack.partition.clone())
    }

    /// A root with a clipped, scrolled panel of three rows, one of which has
    /// fixed content, and an overlay with a `GlobalZIndex`.
    fn tree(world: &mut World) -> [Entity; 6] {
        let root = world
            .spawn(Node {
                width: Val::Percent(100.),
                height: Val::Percent(100.),
                ..default()
            })
            .id();
        let panel = world
            .spawn((
                Node {
                    width: Val::Px(300.),
                    height: Val::Px(50.),
                    flex_direction: FlexDirection::Column,
                    overflow: Overflow::scroll_y(),
                    ..default()
                },
                ScrollPosition(Vec2::ZERO),
                ChildOf(root),
            ))
            .id();
        let rows = [0, 1, 2].map(|i| {
            world
                .spawn((
                    Node {
                        height: Val::Px(30.),
                        ..default()
                    },
                    ZIndex(i),
                    ChildOf(panel),
                ))
                .id()
        });
        world
            .entity_mut(rows[1])
            .insert(ContentSize::fixed_size(Vec2::new(40., 20.)));
        let overlay = world
            .spawn((
                Node {
                    width: Val::Px(100.),
                    height: Val::Px(20.),
                    ..default()
                },
                GlobalZIndex(5),
                Outline::new(Val::Px(2.), Val::ZERO, bevy_color::Color::WHITE),
                ChildOf(root),
            ))
            .id();
        [root, panel, rows[0], rows[1], rows[2], overlay]
    }

    fn settled() -> (Pair, [Entity; 6]) {
        let mut pair = Pair::new();
        let tree = pair.change(tree);
        pair.frame();
        pair.settle();
        (pair, tree)
    }

    #[test]
    fn a_frame_with_no_change_skips_all_three_passes() {
        let (mut pair, _) = settled();
        let before = pair.counts();
        for _ in 0..3 {
            assert_eq!(pair.frame(), (0, 0, 0));
        }
        let after = pair.counts();
        assert_eq!(after.layout.skips - before.layout.skips, 3);
        assert_eq!(after.stack.skips - before.stack.skips, 3);
        assert_eq!(after.clipping.skips - before.clipping.skips, 3);
    }

    #[test]
    fn always_run_runs_the_passes_on_a_frame_with_no_change() {
        let (mut pair, _) = settled();
        let before = pair.reference.world().resource::<UiPassSkips>().layout.runs;
        pair.frame();
        let after = pair.reference.world().resource::<UiPassSkips>().layout.runs;
        assert_eq!(after - before, 1);
    }

    /// Applies `change`, checks that the frame after it runs the passes named
    /// and matches the reference, and that the frames after settle.
    fn changing(
        change: impl Fn(&mut World, [Entity; 6]),
        layout: bool,
        stack: bool,
        clipping: bool,
    ) {
        let (mut pair, tree) = settled();
        pair.change(|world| change(world, tree));
        let (l, s, c) = pair.frame();
        assert!(!layout || l == 1, "layout did not run");
        assert!(!stack || s == 1, "stack did not run");
        assert!(!clipping || c == 1, "clipping did not run");
        pair.settle();
    }

    #[test]
    fn a_changed_node_runs_layout_and_clipping() {
        changing(
            |world, [.., row, _, _]| {
                world.get_mut::<Node>(row).unwrap().height = Val::Px(45.);
            },
            true,
            false,
            true,
        );
    }

    #[test]
    fn a_changed_content_size_runs_layout() {
        changing(
            |world, [_, _, _, row, _, _]| {
                world
                    .entity_mut(row)
                    .insert(ContentSize::fixed_size(Vec2::new(80., 25.)));
            },
            true,
            false,
            false,
        );
    }

    #[test]
    fn an_added_child_runs_all_three() {
        changing(
            |world, [_, panel, ..]| {
                world.spawn((
                    Node {
                        height: Val::Px(10.),
                        ..default()
                    },
                    ChildOf(panel),
                ));
            },
            true,
            true,
            true,
        );
    }

    #[test]
    fn a_despawned_child_runs_all_three() {
        changing(
            |world, [_, _, row, ..]| {
                world.despawn(row);
            },
            true,
            true,
            true,
        );
    }

    #[test]
    fn a_removed_node_component_runs_all_three() {
        changing(
            |world, [.., overlay]| {
                world.entity_mut(overlay).remove::<Node>();
            },
            true,
            true,
            true,
        );
    }

    #[test]
    fn reordered_children_run_all_three() {
        changing(
            |world, [_, panel, a, b, c, _]| {
                world.entity_mut(panel).replace_children(&[c, a, b]);
            },
            true,
            true,
            true,
        );
    }

    #[test]
    fn a_child_made_a_root_runs_all_three() {
        changing(
            |world, [.., overlay]| {
                world.entity_mut(overlay).remove::<ChildOf>();
            },
            true,
            true,
            true,
        );
    }

    #[test]
    fn a_changed_ui_transform_runs_layout_and_clipping() {
        changing(
            |world, [_, panel, ..]| {
                *world.get_mut::<UiTransform>(panel).unwrap() =
                    UiTransform::from_translation(Val2::px(7., 3.));
            },
            true,
            false,
            true,
        );
    }

    #[test]
    fn a_changed_zindex_runs_the_stack() {
        changing(
            |world, [_, _, row, ..]| {
                world.get_mut::<ZIndex>(row).unwrap().0 = 9;
            },
            false,
            true,
            false,
        );
    }

    #[test]
    fn a_removed_zindex_runs_the_stack() {
        changing(
            |world, [_, _, row, ..]| {
                world.entity_mut(row).remove::<ZIndex>();
            },
            false,
            true,
            false,
        );
    }

    #[test]
    fn a_changed_global_zindex_runs_the_stack() {
        changing(
            |world, [.., overlay]| {
                world.get_mut::<GlobalZIndex>(overlay).unwrap().0 = -1;
            },
            false,
            true,
            false,
        );
    }

    #[test]
    fn an_added_global_zindex_runs_the_stack() {
        changing(
            |world, [_, _, _, row, _, _]| {
                world.entity_mut(row).insert(GlobalZIndex(3));
            },
            false,
            true,
            false,
        );
    }

    #[test]
    fn a_removed_global_zindex_runs_the_stack() {
        changing(
            |world, [.., overlay]| {
                world.entity_mut(overlay).remove::<GlobalZIndex>();
            },
            false,
            true,
            false,
        );
    }

    #[test]
    fn a_changed_scroll_position_runs_layout() {
        changing(
            |world, [_, panel, ..]| {
                world.get_mut::<ScrollPosition>(panel).unwrap().0.y = 20.;
            },
            true,
            false,
            false,
        );
    }

    #[test]
    fn a_removed_outline_runs_layout() {
        changing(
            |world, [.., overlay]| {
                world.entity_mut(overlay).remove::<Outline>();
            },
            true,
            false,
            false,
        );
    }

    #[test]
    fn an_added_override_clip_runs_clipping() {
        changing(
            |world, [_, _, row, ..]| {
                world.entity_mut(row).insert(OverrideClip);
            },
            false,
            false,
            true,
        );
    }

    #[test]
    fn a_disabled_subtree_runs_all_three_and_so_does_enabling_it() {
        let (mut pair, [_, panel, ..]) = settled();
        pair.change(|world| {
            world.entity_mut(panel).insert(Disabled);
        });
        assert_eq!(pair.frame(), (1, 1, 1));
        pair.settle();
        pair.change(|world| {
            world.entity_mut(panel).remove::<Disabled>();
        });
        assert_eq!(pair.frame(), (1, 1, 1));
        pair.settle();
    }

    #[test]
    fn a_resized_window_runs_layout() {
        changing(
            |world, _| {
                let mut cameras = world.query::<&mut Camera>();
                let mut camera = cameras.single_mut(world).unwrap();
                let size = UVec2::new(800, 120);
                camera.computed.target_info.as_mut().unwrap().physical_size = size;
                camera.viewport.as_mut().unwrap().physical_size = size;
            },
            true,
            false,
            false,
        );
    }

    #[test]
    fn a_changed_scale_factor_runs_layout() {
        changing(
            |world, _| {
                let mut cameras = world.query::<&mut Camera>();
                let mut camera = cameras.single_mut(world).unwrap();
                camera.computed.target_info.as_mut().unwrap().scale_factor = 2.;
            },
            true,
            false,
            false,
        );
    }

    #[test]
    fn a_changed_ui_scale_runs_layout() {
        changing(
            |world, _| {
                world.resource_mut::<UiScale>().0 = 1.5;
            },
            true,
            false,
            false,
        );
    }

    #[test]
    fn a_changed_target_camera_runs_layout() {
        changing(
            |world, [root, ..]| {
                let other = world.spawn(camera(UVec2::new(640, 480), 1.)).id();
                world.entity_mut(root).insert(UiTargetCamera(other));
            },
            true,
            false,
            false,
        );
    }

    #[test]
    fn an_output_written_by_another_system_is_put_back() {
        changing(
            |world, [_, panel, ..]| {
                world.get_mut::<ComputedNode>(panel).unwrap().size = Vec2::new(1., 1.);
                *world.get_mut::<UiGlobalTransform>(panel).unwrap() = UiGlobalTransform::default();
                world.get_mut::<ComputedStackIndex>(panel).unwrap().0 = 99;
            },
            true,
            true,
            true,
        );
    }
}
