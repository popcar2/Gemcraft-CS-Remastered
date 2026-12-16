# Benchmarks

Measured 2026-12-14 on a laptop with a 16-thread CPU and an RTX 4060, at
2560x1440 on a hidden 60 Hz screen (gamescope), without sound output. The
original ran through Proton (Proton-CachyOS 11). Both versions got the same
save, the same clicks and, in each test, the same game file.

Frame rates are distinct pictures seen on screen, counted from outside. The
recomp draws smoothed frames between the game's own 30 a second, so its 60 is
not 60 steps of game logic.

## Worst case: 3,000 monsters for 5 minutes

Measured 2026-12-15, same machine and setup as above. Field F3 with a
modified game file: 400 monsters per wave and an orb that cannot be
destroyed. One run per version and mode, with the recomp build of that day.

The 5 minutes start when 3,000 monsters are on the field, 3,348 game frames
after Play. From there to the end the field holds 3,000-3,400 (counted in
offline runs of the recomp). The original's game runs slower under this load,
so its 5 minutes start later on the clock (224 s after Play instead of 112 s)
but at the same point in the battle.

| | Original | Recomp, vsync on | Recomp, uncapped |
|---|---|---|---|
| Frame rate | 14.3 fps | 59.7 fps | 456 fps (402-496) |
| Game logic | about 14 steps/s (half speed) | 30-31 steps/s | 30-31 steps/s |
| Game frame (logic), CPU time | about 70 ms (median 67), drawing included | 12.6 ms (max 15.0) | 15.1 ms (max 17.1) |
| Scene build per game frame | part of the 70 ms | 4.1 ms | 4.7 ms |
| Gap between frames, 99% under | 153 ms | 21 ms | 36 ms (seen at 60 Hz) |
| Longest freeze | 165 ms | 51 ms | 158 ms (seen at 60 Hz) |
| CPU | 2.5 cores | 0.8 cores | 1.6 cores |
| Memory | 0.9 GB | 1.86 GB | 1.82 GB |

"Uncapped" is vsync off with max FPS unlimited (Remaster Options). The hidden
screen shows only 60 Hz, so its frame rate is the recomp's own count of GPU
renders (`GCCS_GPU_STATS`), at about 1.9 ms of CPU each; the gap and freeze
rows for it are measured on screen. The original has no uncapped mode: its
30 fps limit is part of the game.

Game frame times for the recomp are the per-second means from its own
`[window]` stats line (`GCCS_WINDOW_STATS`) over the five minutes; the scene
build is extra work on the same thread, so the game thread spends about 17 ms
(vsync) or 20 ms (uncapped) of each 33 ms step. The original gives no such
count. In Flash each picture is one game frame, logic and drawing together on
one thread, so its figure is the time between its pictures as seen on screen
(4,289 pictures; mean 69.7 ms, median 66.8 ms). That is a wall-clock time and
includes drawing, so it is not a pure logic figure.

The original's frame rate was steady over the five minutes (14.1-14.7 fps per
minute), as was the recomp's with vsync on (59.5-59.9).
