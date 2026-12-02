# ALS body layer blend

The installed AB_Als_Layering graph now uses one [Body Layer Blend node](../src/animation_graph_ext/body_layer_blend.rs) for the five mesh-space stages and the two local stages. The [graph asset](../assets/ALS/Character/AnimationInstances/AB_Als_Layering/AnimGraph.animgraph.ron) supplies the original branch filters and the six dynamic arm/hand weights. It has 94 nodes instead of 103. The three removed constant weight nodes supplied the fixed unit weights for pelvis, spine and head.

The node builds independent masks and only computes the ancestor rotations each source needs. Local arm blending precedes hand overrides. High-precision source clips use their actual compact bone order. Projected Bevy poses use the skeleton's reference components and the same normalized weighted arm rotation as the original nodes. An omitted-bone LOD, morph weights or an incompatible layout can use the original ordered operations inside the node. The ordinary Layered Bone Blend remains available to existing graph assets. Update order, cache requests, clocks and root motion follow the original graph, and the existing final curve override and its synchronization preview remain connected.

## Playground performance

Windows, Ryzen 9 5900X, Release. The local Playground at `f781518` used animation graph revision `8f181283` and the same local Bevy 0.20.1 build in all variants. An offscreen 64×36 target and a schedule runner replaced the window. The real scene, physics, attached rifle and camera ran with a fixed 60 Hz simulation step. One character ran 430 valid frames per trial. The first 70 were excluded from timing. The following three variants ran once in each of the six possible orders, for 2,160 timed frames per variant. Bone and curve capture was disabled in timing runs.

The ordered control uses the same new graph and metadata routing, but executes the original seven per-bone operations. It exists only in the measurement build. The stock graph was installed from the exact asset at `cd1d1a1` in the same executable. A separate executable built from the original commit matched this control across all 34,375 final bone-frames, including both rifle tests. Each cell shows P50 / P95 in microseconds.

| All measured frames | Stock seven | Single node, ordered control | Single node, fused | Fused P50 saving vs stock |
|---|---:|---:|---:|---:|
| Body layer subtree | 515.5 / 712.5 | 420.8 / 569.1 | 372.6 / 512.9 | 27.7% |
| ALS post-physics graph evaluation | 3246.1 / 5506.0 | 3079.2 / 5271.6 | 2971.3 / 5180.7 | 8.5% |
| Playground Main schedule | 8674.1 / 13328.7 | 8511.0 / 13274.3 | 8354.1 / 13106.4 | 3.7% |

| Strafe aiming, including acceleration and reversal | Stock seven | Ordered control | Fused | Fused P50 saving |
|---|---:|---:|---:|---:|
| Body layer subtree | 547.1 / 717.5 | 442.2 / 569.6 | 393.9 / 501.4 | 28.0% |
| ALS post-physics graph evaluation | 4190.1 / 5476.6 | 3972.8 / 5190.4 | 3927.0 / 5105.8 | 6.3% |
| Playground Main schedule | 9337.2 / 14099.8 | 9180.5 / 14163.4 | 9129.4 / 14033.0 | 2.2% |

| Active roll | Stock seven | Ordered control | Fused | Fused P50 saving |
|---|---:|---:|---:|---:|
| Body layer subtree | 521.4 / 735.9 | 429.6 / 627.9 | 381.2 / 586.4 | 26.9% |
| ALS post-physics graph evaluation | 2787.4 / 4043.4 | 2653.1 / 3718.2 | 2600.5 / 3815.5 | 6.7% |
| Playground Main schedule | 8104.4 / 13264.3 | 7890.8 / 12602.5 | 7742.5 / 12711.6 | 4.5% |

The subtree timer includes cached inputs. The Main timer also includes the rest of the Playground workload. In the accuracy run, 360 of 360 timed evaluations fused both mesh and local stages, 0 fused the mesh stages and continued with the ordinary local stages, and 0 used the complete ordered fallback. A separate six-pair ablation measured the earlier mesh-fused implementation at 379.2 µs and the mixed-precision local-tail implementation at 373.9 µs P50 for the subtree. The projected local tail is retained. On the 271 mixed-precision frames per round that actually changed, the respective medians were 373.05 and 367.15 µs. The isolated tail change did not consistently reduce the full graph time.

## Accuracy

At frame 25 the character equips the rifle, aims from frames 90–273, strafes in opposite directions from frames 145–264 and requests a roll at frame 305. Bone channels are compared by name, with missing channels checked separately. Rotations use the shortest quaternion arc. The actual barrel-to-muzzle axis uses two descendants of the actor's attached rifle, expressed in the active camera's coordinate system.

| Comparison with the stock graph | Maximum difference |
|---|---:|
| Final pose, local rotation | 0.0002106° |
| Final pose, component-space rotation | 0.0001986° |
| Final pose, component-space translation | 6.643e-07 m |
| Left / right finger local rotations during roll, all finger joints | 2.465e-05° / 1.665e-05° |
| Rifle axis between implementations during moving aim | 0.0001680° |
| Rifle-to-camera absolute angle, stock / fused | 1.249933° / 1.249933° |
| Character position / camera position | 0 m / 3.576e-07 m |

All 34,375 final bone-frames matched by name over 430 frames, including 105 moving-aim frames and 68 roll frames. The body node was also compared before the downstream rig. Its maximum local rotation difference was 0.0001978°. All 10,291 body-curve samples, synchronization weights, sampled animation clocks and root-motion values matched. Acceptance limits were 0.001° for rotations and 0.00001 m for component-space positions. The test measures single-character CPU behavior on the supplied rig.

## Repository regression checks

The Windows run with the repository lockfile passed 1,815 unit tests, including both new body-layer tests. All 47 integration tests passed. Two unit assertions also failed in targeted runs of the original test bodies at `cd1d1a1`: `mantle_initial_root_inverse_uses_the_full_actor_transform` and `local_layered_rotation_preserves_native_double_interpolation`. The assertion text and numeric thresholds matched between revisions.
