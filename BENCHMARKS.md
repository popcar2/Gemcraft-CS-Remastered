# Benchmarks

Measured 2026-12-14 on a laptop with a 16-thread CPU and an RTX 4060, at
2560x1440 on a hidden 60 Hz screen (gamescope), without sound output. The
original ran through Proton (Proton-CachyOS 11). Both versions got the same
save, the same clicks and, in each test, the same game file.

Frame rates are distinct pictures seen on screen, counted from outside. The
recomp draws smoothed frames between the game's own 30 a second, so its 60 is
not 60 steps of game logic.

## Worst case: about 2,500 monsters

Field F3 with a modified game file: at least 304 monsters per wave, and an orb
that cannot be destroyed. One run per version.

| | Original | Recomp |
|---|---|---|
| Normal speed, waves arriving | 20-21 fps | 58-59 fps |
| Normal speed, full field | 18-19 fps | 60 fps |
| Fastest speed | 12-13 fps | 32-33 fps |
| Longest freeze, waves arriving | 248 ms | 53 ms |
| Longest freeze, full field | 157 ms | 36 ms |
| Longest freeze, fastest speed | 214 ms | 81 ms |
| CPU, normal speed | 2.7-2.8 cores | 1.0-1.05 cores |
| CPU, fastest speed | 2.1 cores | 1.3 cores |
| Memory | 0.75 GB | 1.85 GB |

Below 30 fps the original's game logic slows down with the picture. The
recomp kept 30-31 game frames a second at normal speed and 28-31 at the
fastest.

## Long battle: about 900 monsters

As above with at least 100 monsters per wave. One run per version; the recomp's
was stopped after two minutes, so only those compare directly.

| | Original | Recomp |
|---|---|---|
| Frame rate, minutes 1-2 | 30-32 fps | 58-60 fps |
| Longest freeze, minutes 1-2 | 245 ms | 36 ms |
| CPU, minutes 1-2 | 3.7-3.8 cores | 0.55-0.6 cores |
| Memory | 0.75 GB | 1.9 GB |

The original held about 30 fps until it won the battle around minute 8, with
freezes of 245-440 ms in four of the eight measured minutes.

## Ordinary battle (unmodified game, three runs each)

| | Original | Recomp |
|---|---|---|
| Launch to title screen | 12.6-13.8 s | 7.2 s (10.3 s on the first launch) |
| 9 waves, normal speed | 30 fps (see note) | 60 fps |
| CPU, battle paused | 2.9-3.0 cores | 0.16-0.17 cores |
| CPU, 9 waves | 3.0-3.1 cores | 0.22-0.26 cores |
| Memory | 0.71-0.74 GB | 1.9-2.2 GB |

Note: the counter used here read 38-60 for the original, because it counted
half-copied frames twice. The game is made for 30 fps, and the corrected
counter of the tests above showed 30 under a heavier load. The fastest-speed
numbers of this test were dropped: battles ended while they were measured.

## Recomp before and after the 2026-12-14 changes

| | Before | After |
|---|---|---|
| Endurance battle in a window, 12 minutes | 60 falling to 5 fps | steady at about 60 fps |
| Game frame with 2,000 monsters (mean) | 11.9 ms | 6.7 ms |
| Slowest game frame, 6,080-frame battle | 76 ms | 31 ms |
| Garbage collection pauses | 34-70 ms | 18-21 ms |

The "after" window run of 12 minutes used a build with the leak fix but before
the later speedups; the final build was checked for 400 seconds.

## Recomp: typed translator, direct built-ins, faster scene builder

Measured later on 2026-12-14, old and new build in turn, the same scripted
battle and random seed. Means over 550 frames, at 2560x1440.

| | Before | After |
|---|---|---|
| Game frame, 2,000 monsters | 5.9 ms | 3.7 ms |
| Scene build, 2,000 monsters | 3.5 ms | 2.2 ms |
| Game frame, modified game file (2,500 monsters) | 8.2 ms | 4.8 ms |
| Scene build, modified game file | 4.6 ms | 2.8 ms |
| Game frame, endurance battle, ordinary waves | 1.9 ms | 1.65 ms |
| Game frame, 2,000 monsters, in a window | ~9.8 ms | ~6.0 ms |

"Before" reads lower here than the 6.7 ms above: the machine was quieter.

## Recomp: loading times

Measured 2026-12-15 in a window at 2560x1440 (hidden 60 Hz gamescope), old
and new build in turn, twice each, with the same save and clicks. Times are
read from a recording of the window.

| | Before | After |
|---|---|---|
| Launch to title screen | 7.0 s | 2.3-2.9 s |
| Field clicked to battle shown | 8.3-8.4 s | 3.9 s |
| of which loading (the rest is the game's door animation) | 6.3 s | 0.9 s |
| Slowest frame while the battle loads | 1,770 ms | 240 ms |
| Memory after loading a battle | 1.66 GB | 1.69 GB |

What changed: high-resolution copies and work on large bitmaps run as
background tasks in order (`render/work.rs`), pixel loops have AVX2 versions
with identical results, and while the game is loading (frames that draw and
filter many bitmaps, twice in a row) its frames follow one another without
waiting for the 30 fps clock. Battles still run at 30 game frames a second.
Pictures are byte-identical to the old build (15 screenshots from boot to
battle, also with GCCS_NO_ASYNC=1 and GCCS_NO_AVX2=1); 2400 scene builds of a
2,000-monster battle are identical; ThreadSanitizer reports no data race in
the tests or in a full load from boot to battle.
