<p align="center">
  <img src="crates/runtime/assets/icon.png" width="128" height="128" alt="Gemcraft-CS-Remastered icon">
</p>

<h1 align="center">Gemcraft: Chasing Shadows Remastered</h1>

<p align="center">A fan-made remaster of <i>GemCraft: Chasing Shadows</i> for Windows and Linux.</p>

https://github.com/user-attachments/assets/a27da68b-4be5-4092-b0f5-2de88cf33488

---

## Improvements Included

- **Uncapped FPS** - The game is no longer capped at 30fps, all movement is interpolated and the game runs smoothly at 60+ FPS.
- **Significantly better performance** - Runs smoothly even with tens of thousands of monsters onscreen. No longer a powerpoint presentation in your endless runs.
- **Sharper Graphics** - Everything runs at your native resolution with sharper text and vector art. Bitmaps are smoothed with the Lanczos filter.
- **Faster load times**
- **Native Linux version**
- **More minor improvements** - Press tab to quickly enrage a wave, enemies turn smoothly rather than snapping

## Installation

1. Download the EXE from [releases](https://github.com/popcar2/Gemcraft-CS-Remastered/releases/latest)
2. Put it inside the game folder, next to the old EXE. You can find it on Steam by Right Click --> Manage --> Browse Local Files.
3. Run it. The first launch might take a minute as it recompiles the game's old code.

## Simple benchmark (yes, it really is faster)

With 3000 monsters onscreen for 5 minutes:

| | Original | Remaster, uncapped |
|---|---|---|
| Frame rate | ~14.3 fps average | ~456 fps average |
| Game logic | ~14 steps/s (half speed) | ~30 steps/s (full speed) |
| CPU time | ~67ms average | ~15.1 ms average |

## How it works

Essentially, this is a Rust recompilation of Gemcraft, using Ruffle as a base. On first launch it translates the game's ActionScript 3 bytecode into native x86-64 code with Cranelift and caches the result. After that it runs the game directly with no Adobe Flash or AIR runtime, leading to much better performance. Functions that bottlenecked the whole game are rewritten in Rust but still byte-exact, and parallelized so intensive parts of the game run off the main thread.

Vector art is drawn at native resolution, while bitmap art is smoothed with the Lanczos filter. The base game logic still runs at 30 ticks per second, but all movement is interpolated to your screen's refresh rate for much smoother visuals.

There are a few changes made to the renderer to optimize heavily. Anything offscreen is culled, and giant hordes of monsters (2500+) only render the monsters on top instead of rendering tens of thousands of them in the same spot. 

## Building

```sh
cargo build --release
```

Copy `target/release/Gemcraft-CS-Remastered` (`.exe` on Windows) into the game's folder, next to `gc-cs-steam.swf`, and run it.

Run `Gemcraft-CS-Remastered --help` to list developer options.

## License

MIT. See [LICENSE](LICENSE) for the Ruffle credit, and [THIRD-PARTY-LICENSES.md](THIRD-PARTY-LICENSES.md) for the dependencies.

This repository contains no part of the game. You need your own copy of *GemCraft: Chasing Shadows*. The program reads it on your machine.

---

🤖 Yes, AI was used to make this 🤖
