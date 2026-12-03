# Full curve overrides and linked animation callbacks

The benchmark compares the two changes from ALS-Refactored commit `ad2aa062` with the Bevy ALS baseline `b69e4843`. It ran on Windows in Release mode with Bevy 0.20.1, bevy_animation_graph `8f181283`, Playground `f781518b` and a Ryzen 9 5900X.

## Decision

Keep the exact unit-weight curve-table transfer. Full override time fell in all eight independent round pairs, saving 3.40–3.75 µs per frame at P50. It also fell in all 720 timed frames of the two same-input paired replays.

Drop the callback candidate. With only this change enabled, callback P50 rose from 59.85 to 60.90 µs per frame and improved in two of eight rounds. Pairing the same inputs showed a mean saving of 1.1–1.2% across those callbacks. It did not translate into a repeatable saving in the ordinary replay.

The curve-only graph P50 moved from 3.745 to 3.762 ms and the main schedule from 10.276 to 10.384 ms. Per-round graph differences varied from 0.195 ms slower to 0.234 ms faster, while the affected node consistently saved about 0.0036 ms. This replay establishes an operation-level gain. The single-character whole-graph and frame timings do not establish a speedup.

## Four-way Playground comparison

The same executable replayed 430 fixed 60 Hz frames with one character and no window. Timing started at frame 70. Eight rounds balanced the run order across all four variants, giving 2,880 timed frames per variant. Each cell is the median of the eight run P50s / P95s in microseconds. Callback timing ends before the input pose is evaluated. Graph and main schedule timing include upstream work.

| Measured scope (µs) | Baseline | Curve only | Callback only | Both |
|---|---:|---:|---:|---:|
| Full override contexts | 4.90 / 7.81 | 1.35 / 3.55 | 4.80 / 7.75 | 1.40 / 3.50 |
| Native refresh and property-write callbacks | 59.85 / 93.51 | 60.42 / 91.31 | 60.90 / 93.27 | 60.52 / 92.17 |
| Animation graph evaluation | 3745.47 / 6503.21 | 3762.38 / 6681.52 | 3819.95 / 6703.41 | 3775.00 / 6694.40 |
| Main schedule | 10276.05 / 15778.64 | 10383.90 / 16152.94 | 10410.08 / 16163.92 | 10428.12 / 15915.35 |

The graph evaluated two full overrides per timed frame, averaging 30.2 curve keys per call. It also evaluated 7.42 native refresh callbacks and 8.32 property-write callbacks per frame.

## Operation costs

An exact unit-weight override can take the curve table from the temporary input context. Other poses can still share its copy-on-write storage. Fractional overrides multiply each curve by the weight and accumulation adds onto the base curves. Curve timings below cover the table operation alone, with equal prepopulated inputs, 18 alternating-order trials and 512 transfers per trial. Output was checked outside the timer.

Two further replays counted every copy-on-write table detachment at the mutable curve API. Baseline and curve-only runs both detached 7,909 tables and copied 67,475 keys across the 430 frames, with identical counts on every frame. The final transfer saved the rebuild without adding a downstream table copy in this workload.

| Curve keys | Rebuild (ns/table) | Move (ns/table) |
|---:|---:|---:|
| 0 | 8.20 | 1.56 |
| 8 | 349.02 | 1.56 |
| 32 | 1016.21 | 1.56 |
| 64 | 2097.07 | 1.56 |

UE resolves a weak parent once per linked callback. Bevy resolves the owning player’s property state through the graph arena. The callback candidate reuses that state for adjacent writes or a relevancy check followed by writes. The borrow ends before the graph evaluates another input.

Two separate diagnostic replays compared both implementations on each actual callback and full override. Each pair started from the same input state, alternated order eight times and restored the state outside the timer. Cells show the sum per frame, divided by eight, then the median of 360 frames.

| Paired scope (µs/frame, old → new) | Replay 1 | Replay 2 |
|---|---:|---:|
| Full override context | 3.39 → 0.71 | 3.45 → 0.69 |
| Native refresh callbacks | 23.78 → 23.24 | 22.92 → 22.13 |
| Property-write callbacks | 0.65 → 0.66 | 0.65 → 0.65 |
| All measured callbacks | 24.51 → 23.88 | 23.68 → 22.77 |

## Output comparison

All four variants matched the baseline for all 430 frames. The control also matched a separate recording made with the original ALS runtime at `b69e4843`. All 34,375 output bone transforms matched, including translation, rotation and scale. The mounted rifle’s camera-relative barrel direction matched during 105 moving aim frames. All 30 finger bones matched across 68 rifle roll frames (2,040 finger bone-frames). Camera pose, actor motion, speed, overlay and roll state also matched.

At the final override, all 12,871 named curve values matched bit for bit, as did the authority flag, clock and sync observations, root-motion field, property values and their write-frame stamps. These comparisons use the recorded gameplay frames after startup.
