use std::{ops::Range, sync::Arc};

use bevy::{
    math::DQuat,
    platform::collections::{HashMap, HashSet},
    prelude::*,
};
use bevy_animation_graph::core::{
    animation_node::{NodeLike, ReflectNodeLike},
    context::{new_context::NodeContext, spec_context::SpecContext},
    edge_data::DataSpec,
    errors::GraphError,
    pose::{BoneId, BonePose, Pose},
    skeleton::Skeleton,
};

use super::{
    animation_context::{AnimationContextState, pose_input_context, pose_input_context_state},
    control_rig_hierarchy::RigTransform,
    interruptible_fsm::with_machine_weight,
    mesh_space_additive::{normalize_pose_rotation, source_pose_rotation_product},
    mesh_space_layered_blend::{blend_local_transform, blend_source_mesh_rotation},
    source_gameplay_tag_input::active_omitted_bones,
    source_pose::{
        SourcePose, normalize_source_rotation, source_bone_order, source_quaternion_product,
    },
    source_stop_nodes::{
        LayerMask, LayeredReference, SourceBranchFilter, merge_layer_context,
        source_layered_root_motion,
    },
};

const PINS: [&str; 9] = [
    "Pelvis",
    "Spine",
    "Head",
    "MeshArmLeft",
    "MeshArmRight",
    "LocalArmLeft",
    "LocalArmRight",
    "HandLeft",
    "HandRight",
];
const WEIGHTS: [&str; 6] = [
    "MeshArmLeftWeight",
    "MeshArmRightWeight",
    "LocalArmLeftWeight",
    "LocalArmRightWeight",
    "HandLeftWeight",
    "HandRightWeight",
];
const STAGES: [Range<usize>; 7] = [0..1, 1..2, 2..3, 3..4, 4..5, 5..7, 7..9];
const EPS: f32 = 1e-5;

/// Five ordered mesh-space body layers, followed by local arm and hand overrides.
#[derive(Reflect, Clone, Debug)]
#[reflect(Default, NodeLike)]
#[type_path = "als_ext"]
pub struct BodyLayerBlendNode {
    /// Pelvis, spine, head, mesh arms, local arms, then hands (left before right).
    pub filters: Vec<Vec<SourceBranchFilter>>,
}

impl Default for BodyLayerBlendNode {
    fn default() -> Self {
        Self {
            filters: vec![Vec::new(); PINS.len()],
        }
    }
}

#[derive(Reflect, Clone, Debug, Default)]
pub(super) struct BodyLayerState {
    pub(super) context: AnimationContextState,
    #[reflect(ignore)]
    plan: Option<Arc<BodyPlan>>,
}

#[derive(Debug)]
struct Bone {
    id: BoneId,
    parent: Option<usize>,
    reference: Transform,
    materialized: bool,
    seed: usize,
    mesh: [f32; 5],
    local: [(usize, f32); 2],
}

#[derive(Debug)]
struct BodyPlan {
    skeleton: AssetId<Skeleton>,
    tick: u32,
    filters: Vec<Vec<SourceBranchFilter>>,
    omitted: Option<Arc<HashSet<BoneId>>>,
    stages: Vec<LayerMask>,
    reference: LayeredReference,
    projected: BoneProgram,
    compact: std::sync::OnceLock<Option<BoneProgram>>,
}

#[derive(Debug)]
struct BoneProgram {
    bones: Vec<Bone>,
    rotation_bones: [Vec<usize>; 6],
    can_project: bool,
    roots_unmasked: bool,
}

fn alpha(raw: f32) -> f32 {
    if raw <= EPS {
        0.0
    } else if raw >= 1.0 - EPS {
        1.0
    } else {
        raw
    }
}

impl BodyPlan {
    fn new(
        node: &BodyLayerBlendNode,
        handle: &Handle<Skeleton>,
        skeleton: &Skeleton,
        tick: u32,
        omitted: Option<Arc<HashSet<BoneId>>>,
    ) -> Self {
        let stages: Vec<_> = STAGES
            .into_iter()
            .map(|range| {
                let filters = node.filters[range]
                    .iter()
                    .map(|group| {
                        group
                            .iter()
                            .map(|f| (f.bone.as_str(), f.blend_depth))
                            .collect()
                    })
                    .collect::<Vec<_>>();
                LayerMask::new(skeleton, &filters)
            })
            .collect();
        let projected = BoneProgram::new(source_bone_order(skeleton), &stages, skeleton);
        Self {
            skeleton: handle.id(),
            tick,
            omitted,
            filters: node.filters.clone(),
            reference: LayeredReference::new(handle, skeleton),
            stages,
            projected,
            compact: Default::default(),
        }
    }

    fn source_program(&self, source: &SourcePose, skeleton: &Skeleton) -> Option<&BoneProgram> {
        if self.projected.matches(source) {
            return Some(&self.projected);
        }
        // Source clips can omit scene nodes that are present in the glTF skeleton.
        self.compact
            .get_or_init(|| {
                source.parent_indices(skeleton)?;
                Some(BoneProgram::new(
                    source.bones.iter().map(|&(id, _)| id).collect(),
                    &self.stages,
                    skeleton,
                ))
            })
            .as_ref()
            .filter(|plan| plan.matches(source))
    }
}

impl BoneProgram {
    fn matches(&self, source: &SourcePose) -> bool {
        source.bones.len() == self.bones.len()
            && source
                .bones
                .iter()
                .zip(&self.bones)
                .all(|((id, _), bone)| *id == bone.id)
    }
    fn new(ids: Vec<BoneId>, stages: &[LayerMask], skeleton: &Skeleton) -> Self {
        let indices: HashMap<_, _> = ids
            .iter()
            .copied()
            .enumerate()
            .map(|(i, id)| (id, i))
            .collect();
        let bones: Vec<_> = ids
            .into_iter()
            .map(|id| {
                let mesh = std::array::from_fn(|i| stages[i].mask.bone_weight(&id));
                // The first three layers have fixed unit weights. A full overwrite makes earlier sources irrelevant.
                let seed = mesh[..3]
                    .iter()
                    .rposition(|&mask| alpha(mask) == 1.0)
                    .map_or(0, |i| i + 1);
                let local = std::array::from_fn(|i| {
                    let stage = &stages[5 + i];
                    (
                        STAGES[5 + i].start + stage.sources.get(&id).copied().unwrap_or(0),
                        stage.mask.bone_weight(&id),
                    )
                });
                Bone {
                    id,
                    parent: skeleton.parent(&id).and_then(|p| indices.get(&p).copied()),
                    reference: skeleton
                        .default_transforms(id)
                        .map(|v| v.local)
                        .unwrap_or_default(),
                    materialized: id != skeleton.root()
                        && skeleton.default_transforms(id).is_some(),
                    seed,
                    mesh,
                    local,
                }
            })
            .collect();
        let mut needed = vec![0u8; bones.len()];
        for (i, bone) in bones.iter().enumerate().rev() {
            needed[i] |= 1 << bone.seed;
            for j in bone.seed..5 {
                if bone.mesh[j] > 0.0 {
                    needed[i] |= 1 << (j + 1);
                }
            }
            if let Some(parent) = bone.parent {
                needed[parent] |= needed[i];
            }
        }
        let rotation_bones = std::array::from_fn(|pose| {
            (0..bones.len())
                .filter(|&i| needed[i] & (1 << pose) != 0)
                .collect()
        });

        let mut affected = vec![false; bones.len()];
        let mut can_project = true;
        let mut roots_unmasked = true;
        for (i, b) in bones.iter().enumerate() {
            let mesh = b.mesh.iter().any(|&w| w > 0.0);
            affected[i] = mesh
                || b.local.iter().any(|&(_, w)| w > 0.0)
                || b.parent.is_some_and(|p| affected[p]);
            // The staged fallback only materializes a missing unanimated ancestor if a layer changes its parent.
            can_project &= b.materialized || !affected[i];
            roots_unmasked &= b.parent.is_some() || !mesh;
        }
        Self {
            bones,
            rotation_bones,
            can_project,
            roots_unmasked,
        }
    }
    fn evaluate<T: BodyTransform>(
        &self,
        weights: &[f32; 9],
        local_count: usize,
        input: impl Fn(usize, usize) -> T,
    ) -> Vec<T> {
        let count = self.bones.len();
        let mut rotations = vec![T::IDENTITY; 7 * count];
        for (pose, bones) in self.rotation_bones.iter().enumerate() {
            if pose > 0 && weights[pose - 1] <= EPS {
                continue;
            }
            let start = pose * count;
            for &i in bones {
                let local = input(pose, i).rotation();
                rotations[start + i] = self.bones[i]
                    .parent
                    .map_or(local, |p| T::product(rotations[start + p], local));
            }
        }
        let mut output = Vec::with_capacity(count);
        for (i, b) in self.bones.iter().enumerate() {
            let mut value = input(b.seed, i);
            let mut rot = rotations[b.seed * count + i];
            for j in b.seed..5 {
                let weight = alpha(b.mesh[j] * weights[j]);
                if weight > 0.0 {
                    let target = input(j + 1, i);
                    value.mesh_translation_scale(target, weight);
                    rot = T::mesh_blend(rot, rotations[(j + 1) * count + i], weight);
                }
            }
            rotations[6 * count + i] = rot;
            value.set_rotation(
                b.parent
                    .map_or(rot, |p| T::relative(rotations[6 * count + p], rot)),
            );
            for &(pin, mask) in &b.local[..local_count] {
                let weight = alpha(mask * weights[pin]);
                if weight > 0.0 {
                    value = value.local_blend(input(pin + 1, i), weight);
                }
            }
            output.push(value);
        }
        output
    }
    fn finish_local_layers(
        &self,
        base: &mut Pose,
        overlays: &[Option<Pose>; 9],
        weights: &[f32; 9],
        start: usize,
    ) {
        for bone in self.bones.iter().filter(|bone| bone.materialized) {
            let mut value = base
                .get_bone(bone.id)
                .map_or(bone.reference, |p| p.to_transform_with_base(bone.reference));
            for &(pin, mask) in &bone.local[start..] {
                let weight = alpha(mask * weights[pin]);
                if weight > 0.0 {
                    let target = overlays[pin]
                        .as_ref()
                        .and_then(|p| p.get_bone(bone.id))
                        .map_or(bone.reference, |p| p.to_transform_with_base(bone.reference));
                    value = value.local_blend(target, weight);
                }
            }
            let blended = BonePose::from_transform(value);
            if let Some(&i) = base.paths.get(&bone.id) {
                base.bones[i] = blended;
            } else {
                base.add_bone(blended, bone.id);
            }
        }
    }
}

impl BodyPlan {
    fn blend(
        &self,
        base: &mut Pose,
        context: &mut AnimationContextState,
        overlays: &[Option<Pose>; 9],
        precise: &[Option<Arc<SourcePose>>; 9],
        weights: &[f32; 9],
        skeleton: &Skeleton,
        first: usize,
    ) {
        let source = context.source_pose_for(base);
        let base_is_projected = source.is_none();
        let no_morphs = std::iter::once(&*base)
            .chain(overlays.iter().flatten())
            .all(|p| p.bones.iter().all(|b| b.weights.is_none()));
        let mut fused = 0;
        if first == 0 && no_morphs && self.omitted.is_none() {
            if let Some(src) = source
                && let Some(program) = self
                    .source_program(src, skeleton)
                    .filter(|p| p.roots_unmasked)
            {
                let compatible =
                    |pin: usize| precise[pin].as_ref().is_some_and(|s| src.same_layout(s));
                if (0..5).all(|i| weights[i] <= EPS || compatible(i)) {
                    // The generic local stage drops source precision when one of its paired inputs is inactive.
                    let locals = STAGES[5..]
                        .iter()
                        .take_while(|range| {
                            (*range).clone().all(|i| weights[i] <= EPS)
                                || (*range).clone().all(&compatible)
                        })
                        .count();
                    let values = program.evaluate(weights, locals, |pin, i| {
                        if pin == 0 {
                            src.bones[i].1
                        } else {
                            precise[pin - 1].as_ref().unwrap().bones[i].1
                        }
                    });
                    let mut out = (**src).clone();
                    for ((_, transform), value) in out.bones.iter_mut().zip(values) {
                        *transform = value;
                    }
                    out.project_into(base);
                    context.source_pose = Some(Arc::new(out));
                    fused = 5 + locals;
                    if fused < STAGES.len()
                        && weights[STAGES[fused].clone()].iter().any(|&w| w <= EPS)
                    {
                        // A single active side switches the stock local stage to projected precision.
                        self.projected
                            .finish_local_layers(base, overlays, weights, locals);
                        context.source_pose = None;
                        fused = STAGES.len();
                    }
                }
            }
            if fused == 0
                && (base_is_projected || precise[0].is_none())
                && self.projected.can_project
                && self.projected.roots_unmasked
            {
                let program = &self.projected;
                let values = program.evaluate(weights, 2, |pin, i| {
                    let b = &program.bones[i];
                    let pose = if pin == 0 {
                        &*base
                    } else if b.materialized {
                        overlays[pin - 1].as_ref().unwrap()
                    } else {
                        return b.reference;
                    };
                    pose.get_bone(b.id)
                        .map_or(b.reference, |p| p.to_transform_with_base(b.reference))
                });
                for (b, t) in program.bones.iter().zip(values) {
                    if b.materialized {
                        if let Some(&i) = base.paths.get(&b.id) {
                            base.bones[i] = BonePose::from_transform(t);
                        } else {
                            base.add_bone(BonePose::from_transform(t), b.id);
                        }
                    } else if let Some(&i) = base.paths.get(&b.id) {
                        base.bones[i].rotation = Some(t.rotation);
                    }
                }
                context.source_pose = None;
                fused = 7;
            }
        }
        for (index, range) in STAGES.into_iter().enumerate().skip(first) {
            if overlays[range.clone()].iter().all(Option::is_none) {
                continue;
            }
            let data = &self.stages[index];
            let w = &weights[range.clone()];
            let poses = &overlays[range.clone()];
            if index < fused {
                let root = skeleton.root();
                let owner = data.sources.get(&root).copied();
                let weight = owner.map_or(0.0, |j| data.mask.bone_weight(&root) * w[j]);
                base.root_motion = source_layered_root_motion(base, poses, w, owner, weight, true);
            } else {
                data.apply(
                    base,
                    context,
                    poses,
                    &precise[range],
                    w,
                    skeleton,
                    &self.reference,
                    index < 5,
                    true,
                );
            }
        }
    }
}

// Keep the source-space f64 and projected Bevy f32 interpolation rules of the ordinary nodes.
trait BodyTransform: Copy {
    type Rotation: Copy;
    const IDENTITY: Self::Rotation;
    fn rotation(self) -> Self::Rotation;
    fn set_rotation(&mut self, q: Self::Rotation);
    fn product(a: Self::Rotation, b: Self::Rotation) -> Self::Rotation;
    fn relative(parent: Self::Rotation, child: Self::Rotation) -> Self::Rotation;
    fn mesh_blend(a: Self::Rotation, b: Self::Rotation, w: f32) -> Self::Rotation;
    fn mesh_translation_scale(&mut self, t: Self, w: f32);
    fn local_blend(self, t: Self, w: f32) -> Self;
}
impl BodyTransform for RigTransform {
    type Rotation = DQuat;
    const IDENTITY: DQuat = DQuat::IDENTITY;
    fn rotation(self) -> DQuat {
        self.rotation
    }
    fn set_rotation(&mut self, q: DQuat) {
        self.rotation = q;
    }
    fn product(a: DQuat, b: DQuat) -> DQuat {
        source_quaternion_product(a, b)
    }
    fn relative(a: DQuat, b: DQuat) -> DQuat {
        normalize_source_rotation(source_quaternion_product(a.conjugate(), b))
    }
    fn mesh_blend(a: DQuat, b: DQuat, w: f32) -> DQuat {
        blend_source_mesh_rotation(a, b, w)
    }
    fn mesh_translation_scale(&mut self, t: Self, w: f32) {
        if w == 1.0 {
            self.translation = t.translation;
            self.scale = t.scale;
        } else {
            let a = f64::from(w);
            self.translation =
                super::source_pose::weighted_add(self.translation * (1.0 - a), t.translation, a);
            self.scale = super::source_pose::weighted_add(self.scale * (1.0 - a), t.scale, a);
        }
    }
    fn local_blend(self, t: Self, w: f32) -> Self {
        blend_local_transform(self, t, w)
    }
}
impl BodyTransform for Transform {
    type Rotation = Quat;
    const IDENTITY: Quat = Quat::IDENTITY;
    fn rotation(self) -> Quat {
        self.rotation
    }
    fn set_rotation(&mut self, q: Quat) {
        self.rotation = q;
    }
    fn product(a: Quat, b: Quat) -> Quat {
        source_pose_rotation_product(a, b)
    }
    fn relative(a: Quat, b: Quat) -> Quat {
        normalize_pose_rotation(source_pose_rotation_product(a.inverse(), b))
    }
    fn mesh_blend(a: Quat, b: Quat, w: f32) -> Quat {
        if w == 1.0 {
            b
        } else {
            super::mesh_space_layered_blend::interpolate_mesh_rotation(a, b, w)
        }
    }
    fn mesh_translation_scale(&mut self, t: Self, w: f32) {
        self.translation = self.translation.lerp(t.translation, w);
        self.scale = self.scale.lerp(t.scale, w);
    }
    fn local_blend(self, target: Self, weight: f32) -> Self {
        super::source_stop_nodes::blend_local_bone(
            &BonePose::from_transform(self),
            &BonePose::from_transform(target),
            weight,
        )
        .to_transform()
    }
}

impl BodyLayerBlendNode {
    fn weights(ctx: &NodeContext) -> Result<[f32; 9], GraphError> {
        let mut weights = [1.0; 9];
        for (i, pin) in WEIGHTS.into_iter().enumerate() {
            weights[3 + i] = ctx.data_back(pin)?.as_f32()?;
        }
        Ok(weights)
    }
    pub(super) fn cached_weights(ctx: &NodeContext) -> Result<Vec<(String, f32)>, GraphError> {
        let mut pins = vec![("Legs".into(), 1.0)];
        pins.extend(
            PINS.into_iter()
                .zip(Self::weights(ctx)?)
                .map(|(p, w)| (p.into(), w)),
        );
        Ok(pins)
    }
}
impl NodeLike for BodyLayerBlendNode {
    fn spec(&self, mut ctx: SpecContext) -> Result<(), GraphError> {
        for p in std::iter::once("Legs").chain(PINS) {
            ctx.add_input_data(p, DataSpec::Pose);
        }
        for p in WEIGHTS {
            ctx.add_input_data(p, DataSpec::F32);
        }
        ctx.add_output_data("Pose", DataSpec::Pose);
        Ok(())
    }
    fn display_name(&self) -> String {
        "ALS Body Layer Blend".into()
    }
    fn update(&self, mut ctx: NodeContext) -> Result<(), GraphError> {
        if self.filters.len() != PINS.len() {
            return Err(GraphError::UnknownErrorNode {
                graph: ctx.graph_context.context_id,
                node: ctx.node_id,
                error: "ALS body blending requires nine branch-filter groups".into(),
            });
        }
        let preview = super::sync_group_phase::source_sync_preview(&ctx);
        let weights = Self::weights(&ctx)?;
        let mut overlays: [Option<Pose>; 9] = Default::default();
        let mut precise: [Option<Arc<SourcePose>>; 9] = Default::default();
        // UE updates each stage's children before its base. Preserve cache ownership and notify order.
        for range in STAGES.into_iter().rev() {
            for pin in range {
                if weights[pin] <= EPS {
                    continue;
                }
                with_machine_weight(weights[pin], || -> Result<(), GraphError> {
                    if preview {
                        ctx.cached_data_back(PINS[pin])?.as_pose()?;
                    } else {
                        overlays[pin] = Some(ctx.data_back(PINS[pin])?.into_pose()?);
                    }
                    Ok(())
                })?;
            }
        }
        let mut base = ctx.data_back("Legs")?.into_pose()?;
        let mut context = pose_input_context_state(&ctx, "Legs").unwrap_or_default();
        for (i, p) in PINS.iter().enumerate() {
            if weights[i] > EPS
                && let Some(layer) = pose_input_context(&ctx, p)
            {
                precise[i] = overlays[i]
                    .as_ref()
                    .and_then(|pose| layer.source_pose_for(pose))
                    .cloned();
                merge_layer_context(&mut context, &layer, weights[i]);
            }
        }
        let mut plan = ctx
            .state::<BodyLayerState>()
            .ok()
            .and_then(|state| state.plan.clone());
        if !preview {
            let assets = &ctx.graph_context.resources.skeleton_assets;
            let mut first = 0;
            if assets.get(&base.skeleton).is_none()
                && let Some((index, pose)) = overlays.iter().enumerate().find_map(|(i, p)| {
                    p.as_ref()
                        .filter(|p| assets.contains(p.skeleton.id()))
                        .map(|p| (i, p))
                })
            {
                base.skeleton = pose.skeleton.clone();
                first = STAGES
                    .iter()
                    .position(|range| range.contains(&index))
                    .unwrap();
            }
            if let Some(skeleton) = assets.get(&base.skeleton) {
                let tick = assets.last_changed().get();
                let omitted = active_omitted_bones(base.skeleton.id());
                if plan.as_ref().is_none_or(|p| {
                    p.skeleton != base.skeleton.id()
                        || p.tick != tick
                        || p.omitted != omitted
                        || p.filters != self.filters
                }) {
                    plan = Some(Arc::new(BodyPlan::new(
                        self,
                        &base.skeleton,
                        skeleton,
                        tick,
                        omitted,
                    )));
                }
                if let Some(plan) = &plan {
                    plan.blend(
                        &mut base,
                        &mut context,
                        &overlays,
                        &precise,
                        &weights,
                        skeleton,
                        first,
                    );
                }
            } else {
                plan = None;
            }
        }
        ctx.set_time(base.timestamp);
        ctx.set_data_fwd("Pose", base);
        *ctx.state_mut::<BodyLayerState>()? = BodyLayerState { context, plan };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy_animation_graph::core::animation_clip::EntityPath;

    #[test]
    fn projected_arm_blend_preserves_the_reference_rotation_at_partial_weight() {
        let base = Transform::from_rotation(Quat::from_rotation_y(-1.4));
        let target = Transform::from_rotation(-Quat::from_rotation_x(1.2));
        let weight = 0.23;
        let reference = BonePose::from_transform(base)
            .scalar_mult(1.0 - weight)
            .linear_add(&BonePose::from_transform(target).scalar_mult(weight));
        let expected = normalize_pose_rotation(reference.rotation.unwrap());
        assert_eq!(base.local_blend(target, weight).rotation, expected);
    }

    #[test]
    fn fused_body_matches_ordered_layers_when_arm_and_finger_ownership_change() {
        let mut skeleton = Skeleton::default();
        let mut path = EntityPath::default().child("armature");
        skeleton.set_root(path.id());
        skeleton.add_bone(path.clone(), Transform::IDENTITY, Transform::IDENTITY);
        skeleton.add_bone(
            path.child("scene_mesh"),
            Transform::IDENTITY,
            Transform::IDENTITY,
        );
        let names = ["root", "pelvis", "spine", "arm", "finger"];
        let mut ids = Vec::new();
        for name in names {
            path = path.child(name);
            let id = path.id();
            skeleton.add_bone(path.clone(), Transform::IDENTITY, Transform::IDENTITY);
            ids.push(id);
        }
        let node = BodyLayerBlendNode {
            filters: [
                ("pelvis", 0),
                ("spine", 3),
                ("head", 0),
                ("arm", 0),
                ("unused", 0),
                ("arm", 0),
                ("unused", 0),
                ("finger", 0),
                ("unused", 0),
            ]
            .map(|(bone, depth)| {
                vec![SourceBranchFilter {
                    bone: bone.into(),
                    blend_depth: depth,
                }]
            })
            .to_vec(),
        };
        let handle = Handle::default();
        let plan = BodyPlan::new(&node, &handle, &skeleton, 0, None);
        let pose = |pin: usize| {
            let mut p = Pose::default();
            for (i, &id) in ids.iter().enumerate() {
                let x = (pin + i) as f32 * 0.13;
                let t = Transform::from_xyz(x, x * 0.5, 0.0)
                    .with_rotation(Quat::from_rotation_y(x) * Quat::from_rotation_x(x * 0.4));
                p.add_bone(BonePose::from_transform(t), id);
            }
            p
        };
        for source_precision in [false, true] {
            for (left, right) in [(0.0, 0.0), (0.3, 0.0), (0.55, 0.8)] {
                let weights = [1., 1., 1., 0.6, 0.7, 0.85, 0.8, left, right];
                let overlays = std::array::from_fn(|i| (weights[i] > EPS).then(|| pose(i + 1)));
                let precise = std::array::from_fn(|i| {
                    overlays[i]
                        .as_ref()
                        .filter(|_| source_precision)
                        .and_then(|p| SourcePose::from_complete_pose(p, &skeleton))
                        .map(Arc::new)
                });
                let mut expected = pose(0);
                let mut expected_context = AnimationContextState {
                    source_pose: source_precision.then(|| {
                        Arc::new(SourcePose::from_complete_pose(&expected, &skeleton).unwrap())
                    }),
                    ..default()
                };
                let mut actual = expected.clone();
                let mut actual_context = expected_context.clone();
                for (i, range) in STAGES.into_iter().enumerate() {
                    if overlays[range.clone()].iter().all(Option::is_none) {
                        continue;
                    }
                    plan.stages[i].apply(
                        &mut expected,
                        &mut expected_context,
                        &overlays[range.clone()],
                        &precise[range.clone()],
                        &weights[range],
                        &skeleton,
                        &plan.reference,
                        i < 5,
                        true,
                    );
                }
                plan.blend(
                    &mut actual,
                    &mut actual_context,
                    &overlays,
                    &precise,
                    &weights,
                    &skeleton,
                    0,
                );
                assert_eq!(
                    actual_context.source_pose.is_some(),
                    expected_context.source_pose.is_some()
                );
                assert_eq!(actual.paths.len(), expected.paths.len());
                for &id in expected.paths.keys() {
                    let a = actual.get_bone(id).unwrap().to_transform();
                    let b = expected.get_bone(id).unwrap().to_transform();
                    assert!(a.translation.distance(b.translation) < 1e-6);
                    let q = if a.rotation.dot(b.rotation) < 0.0 {
                        -b.rotation
                    } else {
                        b.rotation
                    };
                    assert!((a.rotation - q).length() < 1e-5);
                    assert_eq!(a.scale, b.scale);
                }
            }
        }
    }
}
