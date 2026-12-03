use crate::{
    experimental::{UiChildren, UiRootNodes},
    pass_skip::{ChangedUiChildren, Membership, UiPassSkips},
    ui_transform::UiGlobalTransform,
    CalculatedClip, ComputedNode, Display, FixedNode, Node, OverrideClip,
};
use bevy_ecs::{
    change_detection::DetectChanges,
    entity::Entity,
    query::Has,
    system::{Commands, Local, Query, ResMut},
    world::Ref,
};

/// The nodes [`update_clipping_system`] walks, with what it reads and writes.
type ClipQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Ref<'static, Node>,
        Ref<'static, ComputedNode>,
        Ref<'static, UiGlobalTransform>,
        Option<&'static mut CalculatedClip>,
        Has<OverrideClip>,
        Has<FixedNode>,
    ),
>;

/// Updates clipping for all nodes
///
/// Returns early, leaving the same state as a full run would, on a frame where
/// none of its inputs changed since it last ran; see [`UiPassSkips`].
pub fn update_clipping_system(
    mut commands: Commands,
    root_nodes: UiRootNodes,
    mut node_query: ClipQuery,
    ui_children: UiChildren,
    (mut pass_skips, mut last_membership, changed_children_query): (
        Option<ResMut<UiPassSkips>>,
        Local<Option<u64>>,
        ChangedUiChildren,
    ),
    #[cfg(feature = "ghost_nodes")] (added_ghost_nodes, mut removed_ghost_nodes): (
        Query<(), bevy_ecs::query::Added<crate::experimental::GhostNode>>,
        bevy_ecs::lifecycle::RemovedComponents<crate::experimental::GhostNode>,
    ),
) {
    let mut inputs_changed = !changed_children_query.is_empty();
    // A ghost node added or removed changes which nodes are whose UI children.
    #[cfg(feature = "ghost_nodes")]
    {
        let removed_ghost = removed_ghost_nodes.read().count() > 0;
        inputs_changed = inputs_changed || removed_ghost || !added_ghost_nodes.is_empty();
    }
    let mut membership = Membership::default();
    for root_node in root_nodes.iter() {
        membership.add(root_node, &[]);
    }
    membership.next_query();
    for (
        entity,
        node,
        computed_node,
        transform,
        calculated_clip,
        has_override_clip,
        has_fixed_node,
    ) in node_query.iter_mut()
    {
        membership.add(
            entity,
            &[calculated_clip.is_some(), has_override_clip, has_fixed_node],
        );
        // `CalculatedClip` is this system's output; it counts because another
        // system may have written it since, and a full run would put it back.
        inputs_changed = inputs_changed
            || node.is_changed()
            || computed_node.is_changed()
            || transform.is_changed()
            || calculated_clip.is_some_and(|clip| clip.is_changed());
    }
    inputs_changed |= membership.changed_since(&mut last_membership);

    let skip = UiPassSkips::decide(
        pass_skips.as_deref_mut(),
        |skips| &mut skips.clipping,
        inputs_changed,
    );
    #[cfg(not(all(feature = "verify_skipped_passes", debug_assertions)))]
    if skip {
        return;
    }

    let mut writes = 0;
    for root_node in root_nodes.iter() {
        update_clipping(
            &mut commands,
            &ui_children,
            &mut node_query,
            root_node,
            None,
            &mut writes,
        );
    }
    #[cfg(all(feature = "verify_skipped_passes", debug_assertions))]
    assert!(
        !skip || writes == 0,
        "update_clipping_system skipped a frame on which it changes {writes} clips"
    );
}

/// Sets the clip of `entity` and its descendants, counting in `writes` each
/// clip it changes, adds or removes.
fn update_clipping(
    commands: &mut Commands,
    ui_children: &UiChildren,
    node_query: &mut ClipQuery,
    entity: Entity,
    mut maybe_inherited_clip: Option<CalculatedClip>,
    writes: &mut usize,
) {
    let Ok((
        _,
        node,
        computed_node,
        transform,
        maybe_calculated_clip,
        has_override_clip,
        has_fixed_node,
    )) = node_query.get_mut(entity)
    else {
        return;
    };

    // If the UI node entity has an `OverrideClip` or `FixedNode` component, discard any inherited clip rect
    if has_override_clip || has_fixed_node {
        maybe_inherited_clip = None;
    }

    // If `display` is None, clip the entire node and all its descendants.
    if node.display == Display::None {
        maybe_inherited_clip = Some(CalculatedClip::FullyClipped);
    }

    // Update this node's CalculatedClip component
    if let Some(mut calculated_clip) = maybe_calculated_clip {
        if let Some(inherited_clip) = maybe_inherited_clip.as_ref() {
            // Replace the previous calculated clip with the inherited clipping rect
            if *calculated_clip != *inherited_clip {
                *calculated_clip = inherited_clip.clone();
                *writes += 1;
            }
        } else {
            // No inherited clipping rect, remove the component
            commands.entity(entity).remove::<CalculatedClip>();
            *writes += 1;
        }
    } else if let Some(inherited_clip) = maybe_inherited_clip.as_ref() {
        // No previous calculated clip, add a new CalculatedClip component with the inherited clipping rect
        commands.entity(entity).try_insert(inherited_clip.clone());
        *writes += 1;
    }

    // Calculate new clip rectangle for children nodes
    let children_clip = if maybe_inherited_clip
        .as_ref()
        .is_some_and(CalculatedClip::is_fully_clipped)
        || node.overflow.is_visible()
    {
        // The current node doesn't clip, propagate the optional inherited clipping rect to any children
        maybe_inherited_clip
    } else if let Some(clip_from_world) = transform.try_inverse() {
        let mut clip = maybe_inherited_clip.unwrap_or_default();
        clip.push_rect(
            computed_node.resolve_clip_rect(node.overflow, node.overflow_clip_margin),
            clip_from_world,
        );
        Some(clip)
    } else {
        Some(CalculatedClip::FullyClipped)
    };

    for child in ui_children.iter_ui_children(entity) {
        update_clipping(
            commands,
            ui_children,
            node_query,
            child,
            children_clip.clone(),
            writes,
        );
    }
}
