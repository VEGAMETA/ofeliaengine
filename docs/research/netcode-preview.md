# Snapshot clocks and multiplayer preview (E14.9)

Reviewed 2026-12-24 on 8e3ed1d2. See ADR 0074, 0106 and 0107. Independent implementation. No external code or assets imported.

## Evidence and limits

- Valve's [CS2 announcement](https://www.counter-strike.net/cs2) describes sub-tick actions. Its [November 2024 update](https://store.steampowered.com/news/posts/?appids=730&enddate=1731540103&feed=steam_community_announcements) distinguishes packet anomalies from actual missed updates. Report delayed presentation separately from link loss. Neither document establishes the internal Source 2 clock algorithm. Ofelia already timestamps fractional actions and rewinds hit capsules.
- Riot's [VALORANT consistency investigation](https://playvalorant.com/en-us/news/game-updates/valorant-gameplay-consistency-update/) relates buffering to the delay experienced after network changes. Test transitions and recovery as well as steady loss. Blizzard's [Overwatch talk](https://www.gdcvault.com/play/1024001/-Overwatch-Gameplay-Architecture-and) describes shared ECS simulation and prediction. A preview should exercise the same simulation in isolated worlds. See also the [survey and taxonomy](https://web.cs.wpi.edu/~claypool/papers/lag-taxonomy/paper.pdf) on the different roles of prediction, interpolation and time manipulation. No benchmark results transfer directly.
- Source review, ideas only. Valve's [Source SDK 2013](https://github.com/ValveSoftware/source-sdk-2013/blob/master/src/game/client/c_baseentity.cpp) (Source 1, Valve SDK license, GetInterpolationAmount) relates interpolation to update rate. [Mirror](https://github.com/MirrorNetworking/Mirror/blob/master/Assets/Mirror/Core/SnapshotInterpolation/SnapshotInterpolation.cs) (MIT, DynamicAdjustment and Timescale) uses send interval and delivery variance with controlled timeline correction. [Quake III](https://github.com/id-Software/Quake-III-Arena/blob/master/code/client/cl_cgame.c) (GPL, CL_AdjustTimeDelta and CL_SetCGameTime) separates small drift and large jumps and guards against time reversal.
- Editor UX. [Unreal PIE](https://dev.epicgames.com/documentation/unreal-engine/testing-multiplayer-in-unreal-engine) and [network emulation](https://dev.epicgames.com/documentation/en-us/unreal-engine/using-network-emulation-in-unreal-engine) support local instances and impaired links. [Unity Multiplayer Play Mode](https://docs.unity3d.com/Packages/com.unity.multiplayer.playmode@1.3/manual/index.html) groups virtual players. [Godot](https://docs.godotengine.org/en/4.4/tutorials/scripting/debug/overview_of_debugging_tools.html) allows per-instance arguments. Keep start, player count, link settings, pause and peer diagnostics together. An in-process run cannot validate OS scheduling, routing or real-world NAT.

## Audit

The server can send every N ticks. The client assumed N = 1, sampled the clock on reordered snapshots and could rewind its timeline on a large delay change. Its view time continued advancing after the extrapolation horizon. Counters labeled frames were changed inside the entity loop. A snapshot on another channel could precede the reliable welcome carrying ownership and tick rate. Disconnect left the prediction clock active. Exercise these boundaries with the existing virtual transport before changing prediction or the replication codec.

## Reproduction and outcome

Run `cargo test --locked -p engine_net --test net presentation_ -- --nocapture`.
With seed 98, 3 m/s, 64 Hz simulation, 8 Hz snapshots, a clean link, 2 s
warmup and 600 frames at approximately 120 Hz, the original client reversed
40 times. The worst deviation from a 25 mm step was 317.28 mm. With N in
the welcome the delay changes from 1.25 to 8.25 ticks (an intentional extra
109.375 ms of remote presentation latency at this cadence). The same test
reports zero reversals and 0.0702 mm worst deviation. After 350 ms without
packets, view time advanced another 15.87 ticks in 250 ms before the fix and
zero afterwards. A second run with 32 movers exposed a backward clock
correction of 4.01 ticks during a route change. Both regressions are covered.
These are virtual-time correctness measurements. They say nothing about WAN
percentiles or frame throughput. Select a higher send rate for fast action.

Keep the endpoint implementation, baseline codec, prediction rollback, fractional
input and hit queries. Replacing these would confound this comparison. The
existing per-entity history and the finite prediction ring still bound the
usable delay. A long outage can require a forward correction or reconnection.
