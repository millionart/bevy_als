use std::sync::{Arc, OnceLock};

use bevy::{platform::collections::HashMap, prelude::*};
use bevy_animation_graph::core::{
    animation_graph::{AnimationGraph, NodeId, SourcePin, TargetPin},
    animation_node::{AnimationNode, NodeLike, ReflectNodeLike},
    context::{
        graph_context_arena::GraphContextId,
        new_context::{GraphContext, NodeContext},
        node_caches::CachedOutput,
        node_states::StateKey,
        spec_context::{NodeInput, SpecContext, SpecResources},
    },
    edge_data::DataSpec,
    errors::GraphError,
    pose::Pose,
    state_machine::low_level::LowLevelStateId,
};

use crate::extensions::animation_context::{
    AnimationContextState, SourceCachedPoseRequestOrigin, SourceCachedPoseRequestRoute,
    SourceInertializationRequest, pose_input_context_state,
};
use crate::extensions::source_instance::linked_instance_context;

pub const CACHED_POSE_VALUE: &str = "__als_source_cached_pose";

type PoseInputs = OnceLock<Result<Arc<[TargetPin]>, GraphError>>;
type LinkedSchedule = Arc<[(NodeId, SourcePin, bool)]>;

struct GraphCacheNames {
    by_name: HashMap<String, NodeId>,
    by_key: HashMap<String, NodeId>,
    has_uses: bool,
    pose_inputs: HashMap<NodeId, PoseInputs>,
    linked_schedules: HashMap<NodeId, OnceLock<LinkedSchedule>>,
}

#[doc(hidden)]
pub struct PoseCacheIndices(HashMap<usize, GraphCacheNames>);

impl PoseCacheIndices {
    pub(crate) fn new(assets: &Assets<AnimationGraph>) -> Self {
        Self(
            assets
                .iter()
                .map(|(_, graph)| {
                    let mut names = GraphCacheNames {
                        by_name: HashMap::with_capacity(graph.nodes.len()),
                        by_key: HashMap::default(),
                        has_uses: false,
                        pose_inputs: HashMap::default(),
                        linked_schedules: HashMap::default(),
                    };
                    for (&id, node) in &graph.nodes {
                        names.by_name.entry(node.name.clone()).or_insert(id);
                        if let Some(save) = node.try_inner_downcast_ref::<SourceCachedPoseSaveNode>() {
                            names
                                .by_key
                                .entry(saved_cache_key(save, &node.name).to_owned())
                                .or_insert(id);
                        }
                        let is_use = is_cached_pose_use(node);
                        names.has_uses |= is_use;
                        if !is_use {
                            names.pose_inputs.insert(id, OnceLock::new());
                        }
                        if node.try_inner_downcast_ref::<super::SourcePosePassthroughNode>()
                            .is_some_and(|pose| pose.synchronize_groups || !pose.linked_pose_cache_order.is_empty())
                        {
                            names.linked_schedules.insert(id, OnceLock::new());
                        }
                    }
                    (std::ptr::from_ref(graph) as usize, names)
                })
                .collect(),
        )
    }
}

fn with_cache_names<T>(graph: &AnimationGraph, lookup: impl FnOnce(&GraphCacheNames) -> T) -> Option<T> {
    // The index is rebuilt when the graph asset storage changes.
    super::source_gameplay_tag_input::with_pose_cache_indices(|indices| {
        indices.0.get(&(std::ptr::from_ref(graph) as usize)).map(lookup)
    })
    .flatten()
}

fn named_cache_node<'a>(graph: &'a AnimationGraph, name: &str) -> Option<&'a AnimationNode> {
    if let Some(id) = with_cache_names(graph, |nodes| nodes.by_name.get(name).copied()) {
        return id.and_then(|id| graph.nodes.get(&id));
    }
    graph.nodes.values().find(|node| node.name == name)
}

fn saved_pose_node<'a>(graph: &'a AnimationGraph, key: &str) -> Option<&'a AnimationNode> {
    if let Some(id) = with_cache_names(graph, |nodes| nodes.by_key.get(key).copied()) {
        return id.and_then(|id| graph.nodes.get(&id));
    }
    graph.nodes.values().find(|node| {
        node.try_inner_downcast_ref::<SourceCachedPoseSaveNode>()
            .is_some_and(|cache| saved_cache_key(cache, &node.name) == key)
    })
}

fn is_cached_pose_use(node: &AnimationNode) -> bool {
    node.try_inner_downcast_ref::<SourceScopedCachedPoseUseNode>().is_some()
        || node.try_inner_downcast_ref::<SourceCachedPoseUseNode>().is_some()
}

fn has_cached_pose_uses(graph: &AnimationGraph) -> bool {
    with_cache_names(graph, |nodes| nodes.has_uses)
        .unwrap_or_else(|| graph.nodes.values().any(is_cached_pose_use))
}

struct CachedUpdateRequest<'a> {
    owner: (GraphContextId, NodeId),
    ctx: NodeContext<'a>,
    name: &'a str,
    key: &'a str,
    scoped: bool,
    weight: f32,
    forward: bool,
}

fn static_pose_inputs(
    ctx: &NodeContext,
    node: &AnimationNode,
) -> Result<Vec<TargetPin>, GraphError> {
    let resources = ctx.graph_context.resources;
    Ok(node
        .new_spec(SpecResources {
            graph_assets: &resources.animation_graph_assets,
            fsm_assets: &resources.state_machine_assets,
        })?
        .sorted_inputs()
        .into_iter()
        .filter_map(|input| match input {
            NodeInput::Data(pin, DataSpec::Pose) => Some(TargetPin::NodeData(node.id, pin)),
            _ => None,
        })
        .collect())
}

fn collect_cached_requests<'a>(
    ctx: &NodeContext<'a>,
    source: &SourcePin,
    weight: f32,
    forward: bool,
    requests: &mut Vec<CachedUpdateRequest<'a>>,
    path: &mut std::collections::HashSet<NodeId>,
) -> Result<(), GraphError> {
    let SourcePin::NodeData(id, _) = source else {
        return Ok(());
    };
    let graph = ctx.graph_context.graph;
    let node = &graph.nodes[id];
    if !path.insert(*id) {
        return Err(cache_error(
            ctx,
            "Cached update request has a pose cycle".into(),
        ));
    }
    let request =
        if let Some(value) = node.try_inner_downcast_ref::<SourceScopedCachedPoseUseNode>() {
            Some((value.cache_node.as_str(), value.cache_key.as_str(), true))
        } else {
            node.try_inner_downcast_ref::<SourceCachedPoseUseNode>()
                .map(|value| (value.cache_node.as_str(), "", false))
        };
    if let Some((name, key, scoped)) = request {
        let owner = if scoped {
            let requested = requested_cache_key(name, key);
            let local = saved_pose_node(graph, requested);
            local
                .map(|node| (ctx.graph_context.context_id, node.id))
                .or_else(|| {
                    scoped_cache_context(ctx, requested).map(|(context, _, node)| (context, node))
                })
        } else {
            named_cache_node(graph, name)
                .map(|node| (ctx.graph_context.context_id, node.id))
        }
        .ok_or_else(|| cache_error(ctx, format!("Cached update target is missing: {name}")))?;
        if let Some(request) = requests.iter_mut().find(|request| request.owner == owner) {
            if weight > request.weight {
                *request = CachedUpdateRequest {
                    owner,
                    ctx: ctx.graph_context.create_node_context(*id),
                    name,
                    key,
                    scoped,
                    weight,
                    forward,
                };
            }
        } else {
            requests.push(CachedUpdateRequest {
                owner,
                ctx: ctx.graph_context.create_node_context(*id),
                name,
                key,
                scoped,
                weight,
                forward,
            });
        }
    } else {
        let forward = node
            .try_inner_downcast_ref::<crate::extensions::InertializationPassthroughNode>()
            .map_or(forward, |node| {
                node.forward_requests_through_skipped_cached_poses
            });
        let node_ctx = ctx.graph_context.create_node_context(*id);
        let mut visit = |target: &TargetPin, factor: f32| -> Result<(), GraphError> {
            if factor <= 1e-5 {
                return Ok(());
            }
            if let Some(source) = graph.edges_inverted.get(target) {
                collect_cached_requests(ctx, source, weight * factor, forward, requests, path)?;
            }
            Ok(())
        };
        if let Some(inputs) =
            crate::extensions::source_pose_nodes::cached_update_branch_weights(&node_ctx)?
        {
            for (pin, factor) in inputs {
                visit(&TargetPin::NodeData(*id, pin), factor)?;
            }
        } else {
            let cached = with_cache_names(graph, |names| {
                names.pose_inputs.get(id).map(|entry| {
                    entry
                        .get_or_init(|| static_pose_inputs(ctx, node).map(Arc::from))
                        .clone()
                })
            })
            .flatten();
            if let Some(targets) = cached {
                for target in targets?.iter() {
                    visit(target, 1.0)?;
                }
            } else {
                for target in static_pose_inputs(ctx, node)? {
                    visit(&target, 1.0)?;
                }
            }
        }
    }
    path.remove(id);
    Ok(())
}

fn update_cached_requests(requests: Vec<CachedUpdateRequest>) -> Result<(), GraphError> {
    for request in requests {
        crate::extensions::interruptible_fsm::with_absolute_machine_weight(request.weight, || {
            let mut ctx = request.ctx;
            let state_key = if request.scoped {
                StateKey::Default
            } else {
                ctx.graph_context.state_key
            };
            let started = ctx
                .graph_context
                .context_arena
                .get_ref()
                .get_context(request.owner.0)
                .is_some_and(|context| {
                    context
                        .node_caches
                        .is_update_started(request.owner.1, state_key)
                });
            if request.scoped {
                prewarm_scoped_cached_pose(&mut ctx, request.name, request.key)?;
            } else {
                prewarm_cached_pose(&mut ctx, request.name)?;
            }
            if !started {
                let route = SourceCachedPoseRequestRoute {
                    frame: ctx.graph_context.frame_index(),
                    caller: (
                        ctx.graph_context.context_id,
                        ctx.node_id,
                        ctx.graph_context.state_key,
                    ),
                    forward: request.forward,
                };
                ctx.graph_context
                    .context_arena
                    .get_mut()
                    .get_context_mut(request.owner.0)
                    .unwrap()
                    .node_states
                    .get_mut_or_insert_with(
                        request.owner.1,
                        state_key,
                        AnimationContextState::default,
                    )?
                    .cached_pose_request_route = Some(route);
            }
            Ok(())
        })?;
    }
    Ok(())
}

pub(crate) fn prewarm_linked_pose_caches(
    ctx: &NodeContext,
    input: &str,
    order: &[String],
) -> Result<(), GraphError> {
    let graph = ctx.graph_context.graph;
    // The submission order belongs to this node in the indexed graph asset.
    let cached = with_cache_names(graph, |names| {
        names.linked_schedules.get(&ctx.node_id).map(|slot| {
            slot.get_or_init(|| compile_linked_schedule(graph, order)).clone()
        })
    }).flatten();
    if let Some(schedule) = cached {
        return prewarm_linked_from_schedule(
            ctx, input, schedule.iter().map(|(id, source, linked)| (*id, source, *linked)),
        );
    }
    let schedule = linked_pose_schedule(graph, order);
    prewarm_linked_from_schedule(ctx, input, schedule.into_iter().map(|(_, id, source, linked)| (id, source, linked)))
}

fn compile_linked_schedule(graph: &AnimationGraph, order: &[String]) -> LinkedSchedule {
    linked_pose_schedule(graph, order).into_iter()
        .map(|(_, id, source, linked)| (id, (*source).clone(), linked))
        .collect()
}

fn linked_pose_schedule<'g>(
    graph: &'g AnimationGraph,
    order: &[String],
) -> Vec<(usize, NodeId, &'g SourcePin, bool)> {
    let mut schedule = graph
        .nodes
        .values()
        .filter_map(|node| {
            let save = node.try_inner_downcast_ref::<SourceCachedPoseSaveNode>()?;
            let rank = if order.is_empty() {
                save.submission_order
            } else {
                order
                    .iter()
                    .position(|key| key.as_str() == saved_cache_key(save, &node.name))
            }?;
            let source = graph
                .edges_inverted
                .get(&TargetPin::NodeData(node.id, "Pose".to_owned()))?;
            let linked = matches!(source, SourcePin::NodeData(id, _) if graph.nodes[id]
            .try_inner_downcast_ref::<crate::extensions::SourceLinkedInputPoseNode>().is_some());
            Some((rank, node.id, source, linked))
        })
        .collect::<Vec<_>>();
    if !schedule.iter().any(|(_, _, _, linked)| *linked) {
        return Vec::new();
    }
    schedule.sort_by_key(|(rank, ..)| *rank);
    schedule
}

fn prewarm_linked_from_schedule<'s>(
    ctx: &NodeContext,
    input: &str,
    schedule: impl Iterator<Item = (NodeId, &'s SourcePin, bool)>,
) -> Result<(), GraphError> {
    let mut schedule = schedule.peekable();
    if schedule.peek().is_none() {
        return Ok(());
    }
    let graph = ctx.graph_context.graph;
    let Some(source) = graph
        .edges_inverted
        .get(&TargetPin::NodeData(ctx.node_id, input.to_owned()))
    else {
        return Ok(());
    };
    let mut requests = Vec::new();
    collect_cached_requests(
        ctx,
        source,
        crate::extensions::interruptible_fsm::current_machine_weight(),
        false,
        &mut requests,
        &mut default(),
    )?;
    let mut linked = Vec::new();
    for (cache, source, is_linked) in schedule {
        let Some(index) = requests
            .iter()
            .position(|request| request.owner == (ctx.graph_context.context_id, cache))
        else {
            continue;
        };
        let request = requests.remove(index);
        if is_linked {
            linked.push(request);
        } else {
            collect_cached_requests(
                ctx,
                source,
                request.weight,
                request.forward,
                &mut requests,
                &mut default(),
            )?;
        }
    }
    update_cached_requests(linked)
}

pub(crate) fn prewarm_input_cached_poses(
    ctx: &NodeContext,
    inputs: impl IntoIterator<Item = (String, f32)>,
) -> Result<(), GraphError> {
    if !has_cached_pose_uses(ctx.graph_context.graph) {
        return Ok(());
    }
    let mut requests = Vec::new();
    let parent_weight = crate::extensions::interruptible_fsm::current_machine_weight();
    for (pin, weight) in inputs {
        if weight <= 1e-5 {
            continue;
        }
        if let Some(source) = ctx
            .graph_context
            .graph
            .edges_inverted
            .get(&TargetPin::NodeData(ctx.node_id, pin))
        {
            collect_cached_requests(
                ctx,
                source,
                parent_weight * weight,
                false,
                &mut requests,
                &mut default(),
            )?;
        }
    }
    update_cached_requests(requests)
}

pub(crate) fn prewarm_graph_cached_poses<'a>(
    contexts: impl IntoIterator<Item = (NodeContext<'a>, f32)>,
) -> Result<(), GraphError> {
    let mut requests = Vec::new();
    let parent_weight = crate::extensions::interruptible_fsm::current_machine_weight();
    for (ctx, weight) in contexts {
        if !has_cached_pose_uses(ctx.graph_context.graph) {
            continue;
        }
        for (pin, kind) in ctx.graph_context.graph.io_spec.iter_output_data() {
            if *kind != DataSpec::Pose {
                continue;
            }
            if let Some(source) = ctx
                .graph_context
                .graph
                .edges_inverted
                .get(&TargetPin::OutputData(pin.clone()))
            {
                collect_cached_requests(
                    &ctx,
                    source,
                    parent_weight * weight,
                    false,
                    &mut requests,
                    &mut default(),
                )?;
            }
        }
    }
    update_cached_requests(requests)
}

fn saved_cache_key<'a>(cache: &'a SourceCachedPoseSaveNode, node_name: &'a str) -> &'a str {
    if cache.cache_key.is_empty() {
        node_name
    } else {
        cache.cache_key.as_str()
    }
}

fn requested_cache_key<'a>(cache_node: &'a str, cache_key: &'a str) -> &'a str {
    if cache_key.is_empty() {
        cache_node
    } else {
        cache_key
    }
}

fn cache_error(ctx: &NodeContext, message: String) -> GraphError {
    GraphError::UnknownErrorNode {
        graph: ctx.graph_context.context_id,
        node: ctx.node_id,
        error: message,
    }
}

fn use_cached_context_state(
    ctx: &mut NodeContext,
    context_id: GraphContextId,
    cache_id: NodeId,
    state_key: StateKey,
) -> Option<AnimationContextState> {
    let frame = ctx.graph_context.frame_index();
    let caller = (
        ctx.graph_context.context_id,
        ctx.node_id,
        ctx.graph_context.state_key,
    );
    let state = ctx
        .graph_context
        .context_arena
        .get_mut()
        .get_context_mut(context_id)?
        .node_states
        .get_mut_or_insert_with(cache_id, state_key, AnimationContextState::default)
        .ok()?;
    let mut context = state.clone();
    let mut request = context
        .inertialization_request
        .take()
        .filter(|request| request.frame == frame);
    let skipped = context
        .skipped_cached_pose_request
        .take()
        .filter(|request| request.frame == frame);
    if request.is_some() || skipped.is_some() {
        if state
            .cached_pose_request_route
            .is_none_or(|route| route.frame != frame)
        {
            state.cached_pose_request_route = Some(SourceCachedPoseRequestRoute {
                frame,
                caller,
                forward: false,
            });
        }
        let owner = state
            .cached_pose_request_route
            .is_some_and(|route| route.caller == caller);
        let forward = state
            .cached_pose_request_route
            .is_some_and(|route| route.forward);
        if !owner {
            if !forward {
                request = None;
            }
            crate::extensions::animation_context::merge_inertialization_request(
                &mut request,
                skipped.as_ref(),
            );
            if let Some(request) = request.as_mut() {
                for origin in &mut request.cached_pose_origins {
                    origin.owner = false;
                }
            }
        }
        if let Some(request) = request.as_mut() {
            request
                .cached_pose_origins
                .push(SourceCachedPoseRequestOrigin {
                    context_id,
                    node_id: cache_id,
                    state_key,
                    owner,
                });
        }
    }
    context.inertialization_request = request;
    Some(context)
}

pub(crate) fn forward_cached_pose_requests(
    ctx: &mut NodeContext,
    request: &SourceInertializationRequest,
    forward: bool,
) {
    for origin in request
        .cached_pose_origins
        .iter()
        .filter(|origin| origin.owner)
    {
        if let Some(context) = ctx
            .graph_context
            .context_arena
            .get_mut()
            .get_context_mut(origin.context_id)
            && let Ok(state) = context.node_states.get_mut_or_insert_with(
                origin.node_id,
                origin.state_key,
                AnimationContextState::default,
            )
            && let Some(route) = state
                .cached_pose_request_route
                .as_mut()
                .filter(|route| route.frame == request.frame)
        {
            route.forward = forward;
        }
    }
}

fn cached_context_state(ctx: &mut NodeContext, cache_node: &str) -> Option<AnimationContextState> {
    let cache = ctx
        .graph_context
        .graph
        .nodes
        .values()
        .find(|node| node.name == cache_node)?;
    use_cached_context_state(
        ctx,
        ctx.graph_context.context_id,
        cache.id,
        ctx.graph_context.state_key,
    )
}

fn scoped_cached_context_state(
    ctx: &mut NodeContext,
    cache_node: &str,
    cache_key: &str,
) -> Option<AnimationContextState> {
    let requested_key = requested_cache_key(cache_node, cache_key);
    let (context_id, _, cache_id) = scoped_cache_context(ctx, requested_key)?;
    let mut context = use_cached_context_state(ctx, context_id, cache_id, StateKey::Default)?;
    if context.relevant_asset.is_some() && context_id != ctx.graph_context.context_id {
        let arena = ctx.graph_context.context_arena.get_ref();
        let parent =
            |id: &GraphContextId| arena.get_parent_context(*id).map(|parent| parent.ctx_id);
        let state_root =
            std::iter::successors(Some(ctx.graph_context.context_id), parent).find(|id| {
                arena.get_parent_context(*id).is_some_and(|parent| {
                    matches!(parent.state_id.as_ref(), Some(LowLevelStateId::HlState(_)))
                })
            });
        if let Some(state_root) = state_root
            && !std::iter::successors(Some(context_id), parent).any(|id| id == state_root)
        {
            context.relevant_asset = None;
        }
    }
    Some(context)
}

fn scoped_cache_context<'a>(
    ctx: &NodeContext<'a>,
    key: &str,
) -> Option<(GraphContextId, &'a AnimationGraph, NodeId)> {
    let owner = linked_instance_context(ctx, ctx.graph_context.context_id)?;
    let arena = ctx.graph_context.context_arena.get_ref();
    arena.iter_context_ids().find_map(|context_id| {
        let graph_id = arena.get_context(context_id)?.get_graph_id();
        let graph = ctx
            .graph_context
            .resources
            .animation_graph_assets
            .get(graph_id)?;
        let cache = saved_pose_node(graph, key)?;
        (linked_instance_context(ctx, context_id) == Some(owner))
            .then_some((context_id, graph, cache.id))
    })
}

#[derive(Reflect, Clone, Debug, Default, PartialEq)]
#[reflect(Default)]
pub struct SourceContextDefault {
    pub curve: String,
    pub value: f32,
}

fn merge_context_defaults(state: &mut AnimationContextState, defaults: &[SourceContextDefault]) {
    for default in defaults {
        if !default.curve.is_empty() {
            state
                .curves
                .entry(default.curve.clone().into())
                .or_insert(default.value);
        }
    }
}

fn update_cached_pose<'a>(
    ctx: &mut NodeContext<'a>,
    cache_node: &str,
) -> Result<&'a AnimationNode, GraphError> {
    let graph = ctx.graph_context.graph;
    let cache = named_cache_node(graph, cache_node)
        .ok_or_else(|| cache_error(ctx, format!("cached pose node is missing: {cache_node}")))?;
    let cache_id = cache.id;
    let key = ctx.graph_context.state_key;
    if !ctx
        .graph_context
        .node_caches()
        .is_update_started(cache_id, key)
    {
        ctx.graph_context
            .node_caches_mut()
            .mark_update_started(cache_id, key);
        cache.update(
            ctx.graph_context
                .create_node_context(cache_id)
                .with_debugging(cache.should_debug),
        )?;
        ctx.graph_context
            .node_caches_mut()
            .mark_updated(cache_id, key);
    }
    Ok(cache)
}

fn read_cached_pose<'a>(
    ctx: &'a NodeContext,
    cache_id: NodeId,
    cache_node: &str,
) -> Result<&'a CachedOutput, GraphError> {
    ctx.graph_context
        .node_caches()
        .get_cached_output(
            cache_id,
            ctx.graph_context.state_key,
            CACHED_POSE_VALUE,
        )
        .ok_or_else(|| cache_error(ctx, format!("cached pose is missing: {cache_node}")))
}

fn cached_pose_output<'a>(
    ctx: &'a mut NodeContext,
    cache_node: &str,
) -> Result<&'a CachedOutput, GraphError> {
    let cache = update_cached_pose(ctx, cache_node)?;
    read_cached_pose(ctx, cache.id, cache_node)
}

pub fn resolve_cached_pose(ctx: &mut NodeContext, cache_node: &str) -> Result<Pose, GraphError> {
    cached_pose_output(ctx, cache_node)?.as_pose().cloned()
}

pub(crate) fn prewarm_cached_pose(ctx: &mut NodeContext, cache_node: &str) -> Result<(), GraphError> {
    let cache = update_cached_pose(ctx, cache_node)?;
    // A completed save node has already published a pose. Prewarming never consumes it.
    if cache.try_inner_downcast_ref::<SourceCachedPoseSaveNode>().is_some()
        && ctx
            .graph_context
            .node_caches()
            .is_updated(cache.id, ctx.graph_context.state_key)
    {
        return Ok(());
    }
    read_cached_pose(ctx, cache.id, cache_node)?.as_pose().map(|_| ())
}

pub(crate) fn prewarm_scoped_cached_pose(
    ctx: &mut NodeContext,
    cache_node: &str,
    cache_key: &str,
) -> Result<(), GraphError> {
    let requested_key = requested_cache_key(cache_node, cache_key);
    let local_cache = saved_pose_node(ctx.graph_context.graph, requested_key);
    if let Some(local_cache) = local_cache {
        return prewarm_cached_pose(ctx, &local_cache.name);
    }
    let (context_id, graph, cache_id) =
        scoped_cache_context(ctx, requested_key).ok_or_else(|| {
            cache_error(
                ctx,
                format!("scoped cached pose node is missing: {cache_node}"),
            )
        })?;
    let cache_name = &graph.nodes[&cache_id].name;
    let scoped_context = GraphContext {
        context_id,
        graph,
        ..ctx.graph_context.clone()
    }
    .with_state_key(StateKey::Default);
    prewarm_cached_pose(&mut scoped_context.create_node_context(cache_id), cache_name)
}

pub fn resolve_scoped_cached_pose(
    ctx: &mut NodeContext,
    cache_node: &str,
    cache_key: &str,
) -> Result<Pose, GraphError> {
    scoped_cached_pose_output(ctx, cache_node, cache_key)?.as_pose().cloned()
}

fn scoped_cached_pose_output<'a>(
    ctx: &'a mut NodeContext,
    cache_node: &str,
    cache_key: &str,
) -> Result<&'a CachedOutput, GraphError> {
    let requested_key = requested_cache_key(cache_node, cache_key);
    let local_cache = saved_pose_node(ctx.graph_context.graph, requested_key);
    if let Some(local_cache) = local_cache {
        return cached_pose_output(ctx, &local_cache.name);
    }
    let (context_id, _, cache_id) =
        scoped_cache_context(ctx, requested_key).ok_or_else(|| {
            cache_error(
                ctx,
                format!("scoped cached pose node is missing: {cache_node}"),
            )
        })?;
    let caches = &ctx
        .graph_context
        .context_arena
        .get_ref()
        .get_context(context_id)
        .expect("scoped cached pose graph context")
        .node_caches;
    if !caches.is_updated(cache_id, StateKey::Default) {
        return Err(cache_error(
            ctx,
            format!(
                "scoped cached pose is not prewarmed: {cache_node}; cache_context={context_id:?}"
            ),
        ));
    }
    caches
        .get_cached_output(cache_id, StateKey::Default, CACHED_POSE_VALUE)
        .ok_or_else(|| cache_error(ctx, format!("scoped cached pose is missing: {cache_node}")))
}

#[derive(Reflect, Clone, Debug, Default)]
#[reflect(Default, NodeLike)]
#[type_path = "als_ext"]
pub struct SourceCachedPoseSaveNode {
    pub cache_key: String,
    #[reflect(default)]
    pub submission_order: Option<usize>,
}

impl NodeLike for SourceCachedPoseSaveNode {
    fn update(&self, mut ctx: NodeContext) -> Result<(), GraphError> {
        let pose = ctx.cached_data_back("Pose")?;
        ctx.set_time(pose.as_pose()?.timestamp);
        ctx.set_cached_data_fwd(CACHED_POSE_VALUE, pose);
        if let Some(mut context) = pose_input_context_state(&ctx, "Pose") {
            if let Some(order) = self.submission_order {
                let owner = ctx.graph_context.context_id;
                for player in &mut context.sync_players {
                    if player
                        .cached_submission_order
                        .is_none_or(|(context, _)| context != owner)
                    {
                        player.cached_submission_order = Some((owner, order));
                    }
                }
            }
            ctx.replace_state(AnimationContextState {
                cached_pose_request_route: None,
                ..context
            })?;
        }
        Ok(())
    }

    fn spec(&self, mut ctx: SpecContext) -> Result<(), GraphError> {
        ctx.add_input_data("Pose", DataSpec::Pose);
        Ok(())
    }

    fn display_name(&self) -> String {
        "ALS Source Cached Pose Save".to_owned()
    }
}

#[derive(Reflect, Clone, Debug, Default)]
#[reflect(Default, NodeLike)]
#[type_path = "als_ext"]
pub struct SourceCachedPoseUseNode {
    pub cache_node: String,
}

#[derive(Reflect, Clone, Debug, Default)]
#[reflect(Default, NodeLike)]
#[type_path = "als_ext"]
pub struct SourceScopedCachedPoseUseNode {
    pub cache_node: String,
    pub cache_key: String,
    pub context_defaults: Vec<SourceContextDefault>,
}

impl NodeLike for SourceScopedCachedPoseUseNode {
    fn update(&self, mut ctx: NodeContext) -> Result<(), GraphError> {
        let pose = scoped_cached_pose_output(&mut ctx, &self.cache_node, &self.cache_key)?.clone();
        ctx.set_time(pose.as_pose()?.timestamp);
        ctx.set_cached_data_fwd("Pose", pose);
        let mut context = scoped_cached_context_state(&mut ctx, &self.cache_node, &self.cache_key)
            .unwrap_or_default();
        merge_context_defaults(&mut context, &self.context_defaults);
        ctx.replace_state(context)?;
        Ok(())
    }

    fn spec(&self, mut ctx: SpecContext) -> Result<(), GraphError> {
        ctx.add_output_data("Pose", DataSpec::Pose);
        Ok(())
    }

    fn display_name(&self) -> String {
        "ALS Source Scoped Cached Pose Use".to_owned()
    }
}

impl NodeLike for SourceCachedPoseUseNode {
    fn update(&self, mut ctx: NodeContext) -> Result<(), GraphError> {
        let pose = cached_pose_output(&mut ctx, &self.cache_node)?.clone();
        ctx.set_time(pose.as_pose()?.timestamp);
        ctx.set_cached_data_fwd("Pose", pose);
        if let Some(context) = cached_context_state(&mut ctx, &self.cache_node) {
            ctx.replace_state(context)?;
        }
        Ok(())
    }

    fn spec(&self, mut ctx: SpecContext) -> Result<(), GraphError> {
        ctx.add_output_data("Pose", DataSpec::Pose);
        Ok(())
    }

    fn display_name(&self) -> String {
        "ALS Source Cached Pose Use".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linked_schedule_preserves_the_authored_cache_order() {
        let mut graph = AnimationGraph::new();
        let producer = AnimationNode::new("linked", super::super::SourceLinkedInputPoseNode::default());
        let output = AnimationNode::new("output", super::super::SourcePosePassthroughNode {
            synchronize_groups: true,
            ..default()
        });
        let save = |name: &str, submission_order| AnimationNode::new(name, SourceCachedPoseSaveNode {
            cache_key: name.to_owned(), submission_order: Some(submission_order),
        });
        let a = save("a", 0);
        let b = save("b", 1);
        let (first_id, second_id, producer_id, output_id) = (a.id, b.id, producer.id, output.id);
        for node in [producer, a, b, output] {
            graph.add_node(node);
        }
        graph.add_node_parameter_edge(producer_id, "Pose", first_id, "Pose");
        graph.add_node_parameter_edge(producer_id, "Pose", second_id, "Pose");
        let mut assets = Assets::<AnimationGraph>::default();
        let handle = assets.add(graph);
        let graph = assets.get(&handle).unwrap();
        let index = PoseCacheIndices::new(&assets);
        let slot = &index.0[&(std::ptr::from_ref(graph) as usize)].linked_schedules[&output_id];
        let authored = slot.get_or_init(|| compile_linked_schedule(graph, &["b".into(), "a".into()]));
        assert_eq!(authored.iter().map(|(id, ..)| *id).collect::<Vec<_>>(), [second_id, first_id]);
        assert!(authored.iter().all(|(_, _, linked)| *linked));
        let fallback = linked_pose_schedule(graph, &[]);
        assert_eq!(fallback.iter().map(|(_, id, ..)| *id).collect::<Vec<_>>(), [first_id, second_id]);
    }

    #[derive(Reflect, Clone, Debug, Default)]
    #[reflect(Default, NodeLike)]
    struct CacheWeightProbe;

    impl NodeLike for CacheWeightProbe {
        fn update(&self, mut ctx: NodeContext) -> Result<(), GraphError> {
            ctx.state_mut_or_else(Vec::<f32>::new)?
                .push(crate::extensions::interruptible_fsm::current_machine_weight());
            ctx.set_data_fwd("Pose", Pose::default());
            Ok(())
        }

        fn spec(&self, mut ctx: SpecContext) -> Result<(), GraphError> {
            ctx.add_output_data("Pose", DataSpec::Pose);
            Ok(())
        }

        fn display_name(&self) -> String {
            "Cache weight probe".into()
        }
    }

    #[test]
    fn cache_index_refreshes_after_assets_change_without_players() {
        use bevy_animation_graph::core::{
            animation_clip::GraphClip,
            animation_graph::DEFAULT_OUTPUT_POSE,
            animation_graph_player::AnimationGraphPlayer,
            skeleton::Skeleton,
            state_machine::high_level::StateMachine,
        };
        use crate::extensions::{SourceAnimationInputs, post_physics_animation::evaluate_players};

        let mut app = App::new();
        app.init_resource::<Time>()
            .init_resource::<Assets<GraphClip>>()
            .init_resource::<Assets<AnimationGraph>>()
            .init_resource::<Assets<StateMachine>>()
            .init_resource::<Assets<Skeleton>>()
            .add_systems(Update, evaluate_players::<()>);

        let mut graph = AnimationGraph::new();
        let source = AnimationNode::new("source", CacheWeightProbe);
        let cache = AnimationNode::new("original", SourceCachedPoseSaveNode::default());
        let consumer = AnimationNode::new("consumer", SourceCachedPoseUseNode {
            cache_node: "original".into(),
        });
        let cache_id = cache.id;
        let consumer_id = consumer.id;
        graph.add_node_parameter_edge(source.id, "Pose", cache.id, "Pose");
        graph.add_output_data(DEFAULT_OUTPUT_POSE.into(), DataSpec::Pose);
        graph.add_output_data_edge(consumer.id, "Pose", DEFAULT_OUTPUT_POSE);
        for node in [source, cache, consumer] {
            graph.add_node(node);
        }
        let graph = app.world_mut().resource_mut::<Assets<AnimationGraph>>().add(graph);
        let spawn = |app: &mut App| {
            let player = app
                .world_mut()
                .spawn((
                    Name::new("root"),
                    AnimationGraphPlayer::default().with_graph(graph.clone()),
                    SourceAnimationInputs::default(),
                ))
                .id();
            app.world_mut().spawn((Name::new("child"), ChildOf(player)));
            player
        };

        let first = spawn(&mut app);
        app.update();
        let player = app.world().get::<AnimationGraphPlayer>(first).unwrap();
        assert!(
            player.get_default_output_pose().is_some(),
            "initial cached pose failed: {:?}",
            player.get_error(),
        );
        app.world_mut().despawn(first);
        {
            let mut assets = app.world_mut().resource_mut::<Assets<AnimationGraph>>();
            let mut graph = assets.get_mut(&graph).unwrap();
            graph.nodes.get_mut(&cache_id).unwrap().name = "updated".into();
            let mut consumer = AnimationNode::new("consumer", SourceCachedPoseUseNode {
                cache_node: "updated".into(),
            });
            consumer.id = consumer_id;
            graph.nodes.insert(consumer_id, consumer);
        }
        app.update();
        let second = spawn(&mut app);
        app.update();
        let player = app.world().get::<AnimationGraphPlayer>(second).unwrap();
        assert!(
            player.get_default_output_pose().is_some(),
            "updated cached pose after idle asset change failed: {:?}",
            player.get_error(),
        );
    }

    #[test]
    fn indexed_cache_names_preserve_first_match_and_asset_replacements() {
        use bevy_animation_graph::core::skeleton::Skeleton;
        use std::sync::Arc;

        use crate::extensions::{SourceAnimationInputs, source_pose::SourceSkeletonLayouts};

        let mut assets = Assets::<AnimationGraph>::default();
        let mut graph = AnimationGraph::new();
        for _ in 0..2 {
            graph.add_node(AnimationNode::new(
                "duplicate",
                SourceCachedPoseSaveNode {
                    cache_key: "shared".into(),
                    ..default()
                },
            ));
        }
        let asset = assets.add(graph);
        let skeletons = Assets::<Skeleton>::default();
        let layouts = Arc::new(SourceSkeletonLayouts::new(&skeletons));
        let inputs = SourceAnimationInputs::default();
        let check = |assets: &Assets<AnimationGraph>, name: &str| {
            let graph = assets.get(&asset).unwrap();
            let expected = graph.nodes.values().next().unwrap().id;
            let indices = Arc::new(PoseCacheIndices::new(assets));
            inputs.evaluate_with_skeleton_layouts(
                Entity::PLACEHOLDER,
                &layouts,
                None,
                None,
                None,
                Some(&indices),
                || {
                    assert_eq!(named_cache_node(graph, name).unwrap().id, expected);
                    assert_eq!(saved_pose_node(graph, "shared").unwrap().id, expected);
                    assert!(named_cache_node(graph, "missing").is_none());
                    assert!(saved_pose_node(graph, "missing").is_none());
                    if name == "renamed" {
                        assert!(named_cache_node(graph, "duplicate").is_none());
                    }
                    let temporary = graph.clone();
                    assert_eq!(named_cache_node(&temporary, name).unwrap().id, expected);
                },
            );
        };
        check(&assets, "duplicate");
        for node in assets.get_mut(&asset).unwrap().nodes.values_mut() {
            node.name = "renamed".into();
        }
        check(&assets, "renamed");
    }

    #[test]
    fn instance_queue_prewarms_one_linked_cache_with_the_native_maximum() {
        use crate::extensions::{
            LayeredGraphNode, SourceLinkedInputPoseNode, SourceMultiWayBlendNode,
            SourcePosePassthroughNode, interruptible_fsm::with_machine_weight,
            sync_group_phase::SOURCE_SYNC_RESOLVED,
        };
        use bevy::ecs::system::RunSystemOnce;
        use bevy::platform::collections::HashMap;
        use bevy_animation_graph::core::{
            animation_clip::GraphClip,
            animation_graph::{GraphInputPin, TimeUpdate},
            animation_node::AnimationNode,
            context::{
                deferred_gizmos::DeferredGizmos, graph_context::QueryOutputTime,
                graph_context_arena::GraphContextArena, system_resources::SystemResources,
            },
            edge_data::DataValue,
            skeleton::Skeleton,
            state_machine::high_level::StateMachine,
            utils::testing::TestIoEnv,
        };

        #[derive(serde::Deserialize)]
        struct Case {
            requests: Vec<f32>,
            child_update_weights: Vec<f32>,
        }
        #[derive(serde::Deserialize)]
        struct Reference {
            cases: Vec<Case>,
            ranks: std::collections::HashMap<String, usize>,
        }

        let reference: Reference = serde_json::from_str(include_str!(
            "../tests/fixtures/graph/cached_pose_order.json"
        ))
        .unwrap();
        let mut world = World::new();
        world.init_resource::<Assets<AnimationGraph>>();
        world.init_resource::<Assets<GraphClip>>();
        world.init_resource::<Assets<Skeleton>>();
        world.init_resource::<Assets<StateMachine>>();
        let skeleton = world
            .resource_mut::<Assets<Skeleton>>()
            .add(Skeleton::default());
        let fixtures = [true, false].map(|scheduled| {
            let mut layer = AnimationGraph::new();
            layer.add_input_data(GraphInputPin::passthrough("Locomotion"), DataSpec::Pose);
            let input = AnimationNode::new(
                "Linked input",
                SourceLinkedInputPoseNode {
                    input: "Locomotion".into(),
                    output: "Pose".into(),
                    ..default()
                },
            );
            let cached = |name: &str| {
                AnimationNode::new(
                    name,
                    SourceCachedPoseSaveNode {
                        submission_order: scheduled.then(|| reference.ranks[name]),
                        ..default()
                    },
                )
            };
            let save = cached("Locomotion");
            let use_cache = AnimationNode::new(
                "Use Locomotion",
                SourceCachedPoseUseNode {
                    cache_node: save.name.clone(),
                },
            );
            for node in [&input, &save, &use_cache] {
                layer.add_node(node.clone());
            }
            layer.add_node_parameter_edge(input.id, "Pose", save.id, "Pose");
            let root_blend = AnimationNode::new(
                "Body",
                SourceMultiWayBlendNode {
                    desired_alpha_keys: vec!["use_left".into(), "use_legs".into()],
                    desired_alpha_defaults: vec![0.0; 2],
                    normalize_alpha: false,
                    reference_skeleton: skeleton.clone(),
                    ..default()
                },
            );
            layer.add_node(root_blend.clone());
            for (index, (name, key)) in [("Arm Left", "left"), ("Legs", "legs")]
                .into_iter()
                .enumerate()
            {
                let blend = AnimationNode::new(
                    "Request",
                    SourceMultiWayBlendNode {
                        pose_count: 1,
                        desired_alpha_keys: vec![key.into()],
                        desired_alpha_defaults: vec![0.0],
                        normalize_alpha: false,
                        ..default()
                    },
                );
                let body_save = cached(name);
                let body_use = AnimationNode::new(
                    "Use body",
                    SourceCachedPoseUseNode {
                        cache_node: body_save.name.clone(),
                    },
                );
                for node in [&blend, &body_save, &body_use] {
                    layer.add_node(node.clone());
                }
                layer.add_node_parameter_edge(use_cache.id, "Pose", blend.id, "Poses 0");
                layer.add_node_parameter_edge(blend.id, "Pose", body_save.id, "Pose");
                layer.add_node_parameter_edge(
                    body_use.id,
                    "Pose",
                    root_blend.id,
                    format!("Poses {index}"),
                );
            }
            let root = AnimationNode::new(
                "Layer output",
                SourcePosePassthroughNode {
                    synchronize_groups: true,
                    output_time: false,
                    ..default()
                },
            );
            layer.add_node(root.clone());
            layer.add_node_parameter_edge(root_blend.id, "Pose", root.id, "Source");
            layer.add_output_data("Pose".into(), DataSpec::Pose);
            layer.add_output_data_edge(root.id, "Pose", "Pose");
            let layer = world.resource_mut::<Assets<AnimationGraph>>().add(layer);
            let mut node = LayeredGraphNode::new(layer);
            node.internalize_time = true;
            let layer = AnimationNode::new("Layer", node);
            let probe = AnimationNode::new("Probe", CacheWeightProbe);
            let mut outer = AnimationGraph::new();
            outer.add_node(probe.clone());
            outer.add_node(layer.clone());
            outer.add_node_parameter_edge(probe.id, "Pose", layer.id, "Locomotion");
            outer.add_output_data("Pose".into(), DataSpec::Pose);
            outer.add_output_data_edge(layer.id, "Pose", "Pose");
            (
                world.resource_mut::<Assets<AnimationGraph>>().add(outer),
                probe.id,
                scheduled,
            )
        });
        world
            .run_system_once(move |resources: SystemResources| {
                let env = TestIoEnv::default();
                let entities = HashMap::new();
                let mut gizmos = DeferredGizmos::default();
                for (handle, probe, scheduled) in &fixtures {
                    let graph = resources.animation_graph_assets.get(handle).unwrap();
                    for case in &reference.cases {
                        let mut arena = GraphContextArena::new(handle.id());
                        let root_weight = f32::from(case.requests.first() != Some(&0.0));
                        let requests = [case.requests.first(), case.requests.get(1)];
                        let inputs = HashMap::from([
                            (SOURCE_SYNC_RESOLVED.into(), DataValue::Bool(true)),
                            (
                                "use_left".into(),
                                DataValue::F32(f32::from(requests[0].is_some())),
                            ),
                            (
                                "use_legs".into(),
                                DataValue::F32(f32::from(requests[1].is_some())),
                            ),
                            (
                                "left".into(),
                                DataValue::F32(
                                    requests[0]
                                        .copied()
                                        .filter(|weight| *weight > 0.0)
                                        .unwrap_or(1.0),
                                ),
                            ),
                            (
                                "legs".into(),
                                DataValue::F32(
                                    requests[1]
                                        .copied()
                                        .filter(|weight| *weight > 0.0)
                                        .unwrap_or(1.0),
                                ),
                            ),
                        ]);
                        with_machine_weight(root_weight, || {
                            graph.query_with_context(
                                QueryOutputTime::Forced(TimeUpdate::Delta(0.0)),
                                GraphContext::new(
                                    arena.get_toplevel_id(),
                                    graph,
                                    &mut arena,
                                    &resources,
                                    &env,
                                    Entity::PLACEHOLDER,
                                    &entities,
                                    &mut gizmos,
                                    &inputs,
                                ),
                            )
                        })
                        .unwrap();
                        let updates = arena
                            .get_toplevel()
                            .node_states
                            .get::<Vec<f32>>(*probe, StateKey::Default)
                            .cloned()
                            .unwrap_or_default();
                        let expected = if *scheduled {
                            &case.child_update_weights[..]
                        } else {
                            &case.requests[..case.requests.len().min(1)]
                        };
                        assert_eq!(
                            updates.as_slice(),
                            expected,
                            "scheduled={scheduled} requests={:?}",
                            case.requests
                        );
                    }
                }
            })
            .unwrap();
    }

    #[test]
    fn cached_update_request_cycle_returns_a_readable_error() {
        use bevy_animation_graph::core::{
            animation_clip::GraphClip,
            animation_node::AnimationNode,
            context::{
                deferred_gizmos::DeferredGizmos, graph_context_arena::GraphContextArena,
                system_resources::SystemResources,
            },
            skeleton::Skeleton,
            state_machine::high_level::StateMachine,
            utils::testing::TestIoEnv,
        };
        fn query(In(handle): In<Handle<AnimationGraph>>, resources: SystemResources) -> GraphError {
            let graph = resources.animation_graph_assets.get(&handle).unwrap();
            let mut arena = GraphContextArena::new(handle.id());
            let mut gizmos = DeferredGizmos::default();
            let env = TestIoEnv::default();
            let entities = default();
            let inputs = default();
            let context = GraphContext::new(
                arena.get_toplevel_id(),
                graph,
                &mut arena,
                &resources,
                &env,
                Entity::PLACEHOLDER,
                &entities,
                &mut gizmos,
                &inputs,
            );
            prewarm_graph_cached_poses([(context.create_node_context(NodeId::default()), 1.0)])
                .unwrap_err()
        }
        let mut graph = AnimationGraph::new();
        let node = AnimationNode::new(
            "cycle",
            crate::extensions::SourcePosePassthroughNode::default(),
        );
        graph.add_node(node.clone());
        graph.add_node(AnimationNode::new(
            "unused cache",
            SourceCachedPoseUseNode::default(),
        ));
        graph.add_node_parameter_edge(node.id, "Pose", node.id, "Source");
        graph.add_output_data("Pose".into(), DataSpec::Pose);
        graph.add_output_data_edge(node.id, "Pose", "Pose");
        let mut world = World::new();
        world.init_resource::<Assets<AnimationGraph>>();
        world.init_resource::<Assets<GraphClip>>();
        world.init_resource::<Assets<Skeleton>>();
        world.init_resource::<Assets<StateMachine>>();
        let handle = world.resource_mut::<Assets<AnimationGraph>>().add(graph);
        let error = world.run_system_cached_with(query, handle).unwrap();
        assert!(format!("{error:?}").contains("Cached update request has a pose cycle"));
    }

    #[test]
    fn scoped_cache_keeps_pose_and_curves_in_the_owning_linked_instance() {
        use crate::extensions::{
            GlobalPoseInputNode, LayeredGraphNode, interruptible_fsm::InterruptibleFsmNode,
        };
        use bevy::platform::collections::HashMap;
        use bevy_animation_graph::core::{
            animation_clip::GraphClip,
            animation_graph::{AnimationGraph, NodeId},
            animation_node::AnimationNode,
            context::{
                deferred_gizmos::DeferredGizmos, graph_context_arena::GraphContextArena,
                system_resources::SystemResources,
            },
            edge_data::DataValue,
            skeleton::Skeleton,
            state_machine::high_level::StateMachine,
            utils::testing::TestIoEnv,
        };

        fn query(
            In((handles, ids)): In<([Handle<AnimationGraph>; 3], [NodeId; 6])>,
            resources: SystemResources,
        ) {
            let [root, shared, state] = handles.map(|handle| {
                (
                    handle.id(),
                    resources.animation_graph_assets.get(&handle).unwrap(),
                )
            });
            let [first, second, missing, input_id, machine_id, use_id] = ids;
            let mut arena = GraphContextArena::new(root.0);
            let mut gizmos = DeferredGizmos::default();
            let entities = HashMap::new();
            let env = TestIoEnv::default();
            for (instance, expected) in [(first, 1.0), (second, 2.0)] {
                let inputs = [(
                    "input".to_owned(),
                    DataValue::Pose(Pose {
                        timestamp: expected,
                        ..default()
                    }),
                )]
                .into();
                let root_ctx = GraphContext::new(
                    arena.get_toplevel_id(),
                    root.1,
                    &mut arena,
                    &resources,
                    &env,
                    Entity::PLACEHOLDER,
                    &entities,
                    &mut gizmos,
                    &inputs,
                );
                let mut instance_ctx = root_ctx
                    .create_node_context(instance)
                    .create_child_context(shared.0, shared.1, None);
                crate::extensions::animation_context::write_linked_input_context(
                    &mut instance_ctx,
                    bevy_animation_graph::core::animation_graph::GraphInputPin::Passthrough(
                        "external".into(),
                    ),
                    default(),
                )
                .unwrap();
                let mut input_state = instance_ctx.create_node_context(input_id);
                let frame = input_state.graph_context.frame_index();
                let input_state = input_state
                    .state_mut_or_else(AnimationContextState::default)
                    .unwrap();
                input_state.curves.insert("Scope".into(), expected);
                input_state.relevant_asset = Some(crate::extensions::SourceRelevantAsset {
                    duration: expected,
                    weight: 1.0,
                    ..default()
                });
                input_state.inertialization_request = Some(SourceInertializationRequest {
                    frame,
                    duration: 0.2,
                    ..default()
                });
                let state_ctx = instance_ctx
                    .create_node_context(machine_id)
                    .create_child_context(state.0, state.1, None);
                let mut use_ctx = state_ctx.create_node_context(use_id);
                let notify_instance =
                    crate::extensions::source_instance::source_notify_instance_id(&use_ctx)
                        .unwrap();
                prewarm_scoped_cached_pose(&mut use_ctx, "cache", "shared").unwrap();
                state.1.nodes[&use_id].update(use_ctx.clone()).unwrap();
                let pose = state_ctx
                    .node_caches()
                    .get_output_data(use_id, StateKey::Default, "Pose".to_owned())
                    .unwrap()
                    .into_pose()
                    .unwrap();
                assert_eq!(
                    pose.timestamp, expected,
                    "Cache pose crossed linked instances"
                );
                assert_eq!(
                    use_ctx.state::<AnimationContextState>().unwrap().curves
                        [&crate::extensions::SourceCurveName::from("Scope")],
                    expected,
                    "Cache curves crossed linked instances"
                );
                assert_eq!(
                    use_ctx
                        .state::<AnimationContextState>()
                        .unwrap()
                        .relevant_asset
                        .as_ref()
                        .unwrap()
                        .duration,
                    expected
                );
                let request = use_ctx
                    .state::<AnimationContextState>()
                    .unwrap()
                    .inertialization_request
                    .as_ref()
                    .unwrap()
                    .clone();
                assert_eq!(request.cached_pose_origins.len(), 1);
                assert!(request.cached_pose_origins[0].owner);
                let sibling = instance_ctx.create_node_context(machine_id).create_child_context(state.0, state.1,
                    Some(bevy_animation_graph::core::state_machine::low_level::LowLevelStateId::HlState(default())));
                let mut sibling = sibling.create_node_context(use_id);
                let nested = sibling.graph_context.create_node_context(machine_id).create_child_context(state.0, state.1,
                    Some(bevy_animation_graph::core::state_machine::low_level::LowLevelStateId::HlState(default())));
                let mut nested = nested.create_node_context(use_id);
                assert_eq!(
                    crate::extensions::source_instance::source_notify_instance_id(&nested).unwrap(),
                    notify_instance
                );
                assert_eq!(
                    resolve_scoped_cached_pose(&mut nested, "cache", "shared")
                        .unwrap()
                        .timestamp,
                    expected
                );
                assert_eq!(
                    crate::extensions::source_instance::source_notify_instance_id(&sibling)
                        .unwrap(),
                    notify_instance
                );
                assert_eq!(
                    resolve_scoped_cached_pose(&mut sibling, "cache", "shared")
                        .unwrap()
                        .timestamp,
                    expected
                );
                state.1.nodes[&use_id].update(sibling.clone()).unwrap();
                let state_context = sibling.state::<AnimationContextState>().unwrap();
                assert!(state_context.inertialization_request.is_none());
                assert!(state_context.relevant_asset.is_none());
                assert_eq!(
                    state_context.curves[&crate::extensions::SourceCurveName::from("Scope")],
                    expected
                );
                assert!(
                    use_ctx
                        .state::<AnimationContextState>()
                        .unwrap()
                        .relevant_asset
                        .is_some()
                );
                forward_cached_pose_requests(&mut use_ctx, &request, true);
                state.1.nodes[&use_id].update(sibling.clone()).unwrap();
                assert!(
                    sibling
                        .state::<AnimationContextState>()
                        .unwrap()
                        .inertialization_request
                        .is_some()
                );
                state_ctx.context_arena.get_mut().next_frame();
                let frame = state_ctx.frame_index();
                instance_ctx
                    .create_node_context(input_id)
                    .state_mut_or_else(AnimationContextState::default)
                    .unwrap()
                    .inertialization_request = Some(SourceInertializationRequest {
                    frame,
                    duration: 0.3,
                    ..default()
                });
                prewarm_graph_cached_poses([(use_ctx.clone(), 0.25), (sibling.clone(), 0.75)])
                    .unwrap();
                prewarm_graph_cached_poses([(use_ctx.clone(), 0.25)]).unwrap();
                state.1.nodes[&use_id].update(use_ctx.clone()).unwrap();
                state.1.nodes[&use_id].update(sibling.clone()).unwrap();
                assert!(
                    use_ctx
                        .state::<AnimationContextState>()
                        .unwrap()
                        .inertialization_request
                        .is_none(),
                    "The lower-weight state claimed the cached request"
                );
                let request = sibling
                    .state::<AnimationContextState>()
                    .unwrap()
                    .inertialization_request
                    .as_ref()
                    .unwrap();
                assert!(request.cached_pose_origins.last().unwrap().owner);
                assert_eq!(request.duration, 0.3);
                let route = instance_ctx
                    .context_arena
                    .get_ref()
                    .get_context(instance_ctx.context_id)
                    .unwrap()
                    .node_states
                    .get::<AnimationContextState>(
                        shared
                            .1
                            .nodes
                            .values()
                            .find(|node| {
                                node.try_inner_downcast_ref::<SourceCachedPoseSaveNode>()
                                    .is_some()
                            })
                            .unwrap()
                            .id,
                        StateKey::Default,
                    )
                    .unwrap()
                    .cached_pose_request_route
                    .unwrap();
                assert_eq!(
                    route.caller,
                    (sibling.graph_context.context_id, use_id, StateKey::Default)
                );
            }
            let inputs = HashMap::new();
            let root_ctx = GraphContext::new(
                arena.get_toplevel_id(),
                root.1,
                &mut arena,
                &resources,
                &env,
                Entity::PLACEHOLDER,
                &entities,
                &mut gizmos,
                &inputs,
            );
            let missing = root_ctx
                .create_node_context(missing)
                .create_child_context(state.0, state.1, None);
            let mut missing = missing.create_node_context(use_id);
            assert!(prewarm_scoped_cached_pose(&mut missing, "cache", "shared").is_err());
            assert!(resolve_scoped_cached_pose(&mut missing, "cache", "shared").is_err());
            assert!(scoped_cached_context_state(&mut missing, "cache", "shared").is_none());
        }

        let mut graphs = Assets::<AnimationGraph>::default();
        let input = AnimationNode::new(
            "input",
            GlobalPoseInputNode {
                key: "input".into(),
                output: "Pose".into(),
            },
        );
        let cache = AnimationNode::new(
            "cache",
            SourceCachedPoseSaveNode {
                cache_key: "shared".into(),
                ..default()
            },
        );
        let machine = AnimationNode::new("machine", InterruptibleFsmNode::default());
        let mut shared = AnimationGraph::new();
        for node in [&input, &cache, &machine] {
            shared.add_node(node.clone());
        }
        shared.add_node_parameter_edge(input.id, "Pose", cache.id, "Pose");
        let shared = graphs.add(shared);
        let use_cache = AnimationNode::new(
            "use cache",
            SourceScopedCachedPoseUseNode {
                cache_node: "cache".into(),
                cache_key: "shared".into(),
                ..default()
            },
        );
        let mut state = AnimationGraph::new();
        state.add_node(use_cache.clone());
        state.add_output_data("Pose".into(), DataSpec::Pose);
        state.add_output_data_edge(use_cache.id, "Pose", "Pose");
        let state = graphs.add(state);
        let first = AnimationNode::new("first instance", LayeredGraphNode::new(shared.clone()));
        let second = AnimationNode::new("second instance", LayeredGraphNode::new(shared.clone()));
        let missing = AnimationNode::new(
            "missing cache instance",
            LayeredGraphNode::new(state.clone()),
        );
        let mut root = AnimationGraph::new();
        root.add_node(first.clone());
        root.add_node(second.clone());
        root.add_node(missing.clone());
        let root = graphs.add(root);
        let mut world = World::new();
        world.insert_resource(graphs);
        world.insert_resource(Assets::<GraphClip>::default());
        world.insert_resource(Assets::<Skeleton>::default());
        world.insert_resource(Assets::<StateMachine>::default());
        world
            .run_system_cached_with(
                query,
                (
                    [root, shared, state],
                    [
                        first.id,
                        second.id,
                        missing.id,
                        input.id,
                        machine.id,
                        use_cache.id,
                    ],
                ),
            )
            .unwrap();
    }

    #[test]
    fn source_cache_nodes_use_source_visible_pose_pin_names() {
        assert_eq!(CACHED_POSE_VALUE, "__als_source_cached_pose");
        assert!(
            SourceCachedPoseSaveNode::default()
                .display_name()
                .contains("Save")
        );
        assert!(
            SourceCachedPoseUseNode::default()
                .display_name()
                .contains("Use")
        );
        assert!(
            SourceScopedCachedPoseUseNode::default()
                .display_name()
                .contains("Use")
        );
    }

    #[test]
    fn scoped_cache_key_overrides_only_the_internal_lookup_identity() {
        let cache = SourceCachedPoseSaveNode {
            cache_key: "ab_als_crouching:movement".to_owned(),
            ..default()
        };
        assert_eq!(
            saved_cache_key(&cache, "Save cached pose 'Movement'"),
            "ab_als_crouching:movement"
        );
        assert_eq!(
            saved_cache_key(
                &SourceCachedPoseSaveNode::default(),
                "Save cached pose 'Movement'"
            ),
            "Save cached pose 'Movement'"
        );
        assert_eq!(
            requested_cache_key("Save cached pose 'Movement'", "ue-cache:movement"),
            "ue-cache:movement"
        );
        assert_eq!(
            requested_cache_key("Save cached pose 'Movement'", ""),
            "Save cached pose 'Movement'"
        );
    }

    #[test]
    fn context_defaults_fill_missing_curves_without_overwriting_cached_curves() {
        let mut state = AnimationContextState::default();
        state.curves.insert("PoseStanding".into(), 1.0);
        merge_context_defaults(
            &mut state,
            &[
                SourceContextDefault {
                    curve: "PoseCrouching".to_owned(),
                    value: 0.0,
                },
                SourceContextDefault {
                    curve: "PoseStanding".to_owned(),
                    value: 0.0,
                },
            ],
        );
        assert_eq!(
            state
                .curves
                .get(&crate::extensions::SourceCurveName::from("PoseCrouching")),
            Some(&0.0)
        );
        assert_eq!(
            state
                .curves
                .get(&crate::extensions::SourceCurveName::from("PoseStanding")),
            Some(&1.0)
        );
    }
}
