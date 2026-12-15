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
| Gap between frames, 99% under | 153 ms | 21 ms | 36 ms (seen at 60 Hz) |
| Longest freeze | 165 ms | 51 ms | 158 ms (seen at 60 Hz) |
| CPU | 2.5 cores | 0.8 cores | 1.6 cores |
| Memory | 0.9 GB | 1.86 GB | 1.82 GB |

"Uncapped" is vsync off with max FPS unlimited (Remaster Options). The hidden
screen shows only 60 Hz, so its frame rate is the recomp's own count of GPU
renders (`GCCS_GPU_STATS`), at about 1.9 ms of CPU each; the gap and freeze
rows for it are measured on screen. The original has no uncapped mode: its
30 fps limit is part of the game.

The original's frame rate was steady over the five minutes (14.1-14.7 fps per
minute), as was the recomp's with vsync on (59.5-59.9).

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
