# CS2 Demo Upgrade

CS2 Demo Upgrade is a tool that converts older CS2 demos from **1.39.4.8** through **1.41.4.1** to **1.41.5.5** (AG2 update). Note that this is only an attempt for such conversion, and it is not 100% accurate due to being a reverse engineered process, but visually it is mostly acceptable.

## Quick start

Download [latest release.](https://github.com/ChetdeJong/cs2-demo-upgrade/releases) Drop demo(s) or folder with demos onto .exe file and it will create *_upgraded.dem file(s) next to original one(s). You can also use it through CLI, see `./cs2-demo-upgrade.exe -h`

The web version is available at https://cs2-demo-upgrade.chetdejong.com/ <br>However it is limited to one demo at the time and slower due being single threaded because of browser limits. The .exe is noticeably faster.

## Known issues

- Demos that were recorded on maps that were later removed e.g. cs_agency will use their workshop version after converting. In most cases it should be fine unless map gets major update some time in future. The reason for this is that maps in Valve's compatibility list (`maps/workshop_compatibility_versions.txt` in `pak01_dir.vpk`) expect their assets to be available, so some of them they cannot be used because demo will fail to load due missing assets. That's why only active maps are currently mapped to that list e.g. de_anubis.

# Technical overview

## CS2 Demo structure

Because a newer CS2 only recognize its own schema and animation contract, upgrading a demo means translating the schema, rewriting every affected entity and baseline to match it, updating asset references, and recreating any new state the older server never recorded.


| Demo Component | Role |
| --- | --- |
| **File header & server info** | Declares the game patch version, build number, class count, and the session resource manifest (which models, particles, and assets to precache). |
| **Entity schema (`SendTables` & `ClassInfo`)** | Describes every entity class (players, weapons, grenades, map props) and the bit layout used to serialize each field. |
| **String tables & baselines** | Lookup tables for game assets, animation definitions, and instancebaseline default entity states that newly created entities inherit from. |
| **Packet frames (net messages)** | Tick by tick stream of game events, user messages (particles, effects), and delta-compressed entity creates, updates, and deletions. |
| **Full-packet checkpoints** | Periodic self-contained snapshots that allow seeking without replaying from the start of the demo. |


## Conversion process

`cs2-demo-upgrade` streams frames through a chain of in-memory upgrade stages in a single pass:

1. **File inspection.** Header getting parsed to validate supported range of patch vesion (`1.39.4.8`–`1.41.4.1`).
2. **Build stage chain.** Based on the patch version, the core decides what stages to run and precomputes schema mappings between source and target classes.
3. **Stream frames.** Each frame flows through the active stages. Unmodified frames pass straight through without decompression or recompression.
4. **Re-encode & write.** Modified frames are re-packed, compressed as needed, and written to a temporary `.partial` file alongside the destination path.
5. **Save & optional verify.** Once conversion finishes, the `.partial` file is renamed to the final output. With optional `--verify`, extra decode-back and structural checks run during and after conversion.

## Conversion stages

There were 3 breaking CS2 updates, and depending on demo version it goes through 1, 2, or all 3 stages. Across schema changing updates (Stages 1 and 3), the converter updates headers, swaps entity schemas, translates baselines and entities, updates resource manifests, and remaps moved asset ids. Each stage then handles what is specific to that update:

### Stage 1: pre 1.40.8.9 to 1.40.8.9 (Viewmodel & first AnimGraph2 update)

Patch `1.40.8.9` removed legacy separate viewmodel entities and moved weapons to AnimGraph2 models under `phase2/` paths.

- **Class & model updates**: Drops removed classes (such as old viewmodels and obsolete panorama entities) and remaps weapon models to their `phase2` AG2 equivalents.
- **Gameplay state recreation**: Tracks player positions across ticks to recreate pawn velocity, runs a weapon state machine to generate `1.40.8.9` weapon animation states (deploy, idle, shoot, reload, inspect, grenade pull/throw, C4 plant), updates player body-group mesh masks, and fixes legacy silenced gunshot sound ids.

### Stage 2: 1.40.8.9–1.41.2.9 to 1.41.3.0 (Weapon Model Path Cleanup)

Patch `1.41.3.0` moved `phase2` weapon models back to standard paths without changing the entity schema. Stage 2 bumps the version to `1.41.3.0`, swaps `phase2` weapon resource ids to their standard variantss on live entities, and watches `instancebaseline` entries so newly created weapons inheriting a `phase2` model get the standard model injected.

### Stage 3: Up to 1.41.4.1 to 1.41.5.5 (Second AG2 update & particle effects)

Patch `1.41.5.5` moved third-person player animation onto server serialized AnimGraph2 pose recipes, reorganized character asset paths and player skeleton bones, and moved weapon muzzle flashes and magazine drops onto explicit user messages.

- **Skeleton & animation tables**: Translates hit/ragdoll bone indices to the `1.41.5.5` player skeleton and injects the required animation lookup tables (worldmodel graph resources, character skeleton, and weapon skeletons).
- **Weapon & pawn linking**: Populates static AG2 controller fields on pawns, links each living pawn's secondary skeleton to its active weapon, switches held weapons into secondary-skeleton animation mode, and strips legacy sequence fields.
- **AG2 simulation & pose recipes**: Tracks each player's movement, view angles, stance, weapon actions, and damage events tick by tick, feeds them into a evaluator running CS2's worldmodel animation graphs and clips, and writes compact cached pose recipes (delta-updated each tick and reset on death).
- **Recreated weapon effects**: Emits muzzle-flash/shell-ejection particle messages and reload-timed magazine-drop messages into each tick's packet stream.

## Assets preparation & build packing

Upgrading demos requires Valve's schemas, model paths, skeletons, and animation graphs. These assets are extracted once into `data/*.json`, then packed into compressed binary blobs embedded directly into the executable during build process.


| Source | Tooling | Assets |
| --- | --- | --- |
| **CS2 game installs (VPKs)** | Scripts in `./scripts/` with `Source2Viewer-CLI` | Patch manifests, `phase2` weapon lists, model/resource remap tables, agent mesh groups, weapon skeletons, bone masks, and stripped AG2 graphs and clips. |
| **Native reference demos (`1.40.8.9`, `1.41.4.1`, `1.41.5.5`)** | `extract-ref` crate | Server-side structures unavailable in VPKs: entity schemas, invariant baseline defaults, animation lookup tables, and static AG2 pawn defaults—cross-checked across multiple demos to avoid leaking match-specific state. |


## Notes

- Research and *most* of the code in this project are AI-assisted.
- Thanks to [LaihoE/demoparser](https://github.com/LaihoE/demoparser) and [related projects](https://github.com/LaihoE/demoparser#acknowledgements) for researching on CS2 demo format, that made this tool possible.
- This project does not accept PRs without prior discussion.
- This project does not provide any technical support, but you are free to create an issue to report bugs.

# License notes

The source code of `cs2-demo-upgrade` is licensed under the **GNU General Public License v3.0 or later (GPL-3.0-or-later)**. You are free to use, modify, and redistribute it under the terms of the GPLv3, with no warranty.

This is an unofficial tool and is not affiliated with or endorsed by Valve. The GPL license applies only to this project's code; structural metadata extracted from CS2 files and demos (schemas, asset paths, skeleton and animation graph definitions in `data/`) remain the property of Valve and is used solely for demo compatibility conversion.

(C) 2026 ChetdeJong
