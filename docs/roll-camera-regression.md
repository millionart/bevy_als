# Roll camera height regression

Updated December 2, 2026. The fix is isolated in ALS commit `8397814a`.

## Reproduction and boundary

The headless Playground ran the same grounded roll on a flat floor. The three heights below are the world-space root socket on the frame before roll entry, the entry frame, and the next frame. Values are in centimeters.

| Runtime | Before | Entry | Next |
| --- | ---: | ---: | ---: |
| UE 5.8.4, original ALS-Refactored 4.18 character and roll montage | 0.15 | 0.15 | 0.15 |
| ALS `f9fdd8a5`, its pinned graph `6d706f6` | 0.15 | 0.15 | 0.15 |
| ALS `8af418d7`, parent of the first failing commit | 0.15 | 0.15 | 0.15 |
| ALS `d00f2138` | 0.15 | −33.85 | 0.15 |
| ALS `206a5a16` | 0.15 | −23.60 | 0.15 |
| ALS `206a5a16` with the fix | 0.15 | 0.15 | 0.15 |

The two adjacent historical builds required the crate visibility correction for `RollSlotCurveHandle` from `135fa402` to compile. Their schedules, movement logic and assets were tested at the listed revisions.

## Cause and repair

`d00f2138` moved the avatar stance offset to the physics schedule without ordering it after the capsule resize. The displayed character could use the new capsule center with the previous mesh offset. Ordinary crouch and stand also reproduced a 34 cm displacement at this commit. At `206a5a16`, the head and shoulder sockets followed the displaced mesh and the camera dropped 4.70 cm at roll entry. Disabling the camera collision queries reproduced exactly the same eye trajectory.

The native reference ran `B_Als_Character` and `AM_Als_Roll` for 270 frames as a locally controlled authority. At entry, the capsule half-height changed from 90 to 56 cm and the local mesh height changed from −92 to −58 cm during the same tick. The reverse change on standing also kept the root at floor height.

The fix orders the mesh offset after the capsule resize and shifts the translation interpolation endpoints by the change in local origin. The focused regression covers crouch and stand with a partially consumed fixed timestep and a following frame with no physics step. It failed before the fix and passed afterward. A separate wall fixture still shortened the camera boom during all 138 rolling frames. The montage clock matched the unfixed run frame for frame. [Capsule resize regression test](../src/tests/actor_movement_clock.rs)

## Remaining investigation

The exact contribution of the later interpolation change in `15446fe7` and a run reverting only the stance scheduling hunk in `d00f2138` remain unmeasured. That commit also moved ragdoll speed sampling. The current baseline and the fixed build passed the Playground ragdoll gate. A paired ragdoll check on `8af418d7` and `d00f2138` remains open.
