# FerroDroid roadmap

**Current target: v0.1.0, our first public alpha.** The source on `main` is experimental. The Cargo workspace version identifies the release target. There is no release tag yet.

The checkpoint IDs below refer to local test builds that predate the public Git history.

| Stage | Scope | Exit criteria |
| --- | --- | --- |
| Local stabilization | Work packages A–E | Regression tests and workspace checks pass |
| Local playtesting | Real Android sessions on CachyOS | The core workflow below passes on a documented setup |
| Local release rehearsal | Clean build and first-run documentation | A fresh checkout works with temporary data and known limitations are recorded |
| First GitHub release | Tag `v0.1.0` and publish the alpha as a pre-release | Review the checks below and decide whether to release |

There is no calendar deadline. A failed check sends the affected change back for another local iteration.

### Local checkpoint at `205fe55`

All five packages are integrated. Local Android playtesting is underway.

- [x] Build debug and release binaries from the working tree with the lockfile and cached dependencies. All 142 workspace tests passed. Strict Clippy and the formatting check passed.
- [x] Test the release CLI and an unprivileged daemon in a temporary directory. Verify socket mode, ping, duplicate start (exit 75), rejection of a privileged operation, clone and delete with the daemon online, and socket cleanup on SIGTERM.
- [x] Exercise the template workflow using test files. Verify four dependent configurations, blocked deletion and derived capture, and rejection of invalid display settings. In a separate concurrency run, the source and 16 concurrent CLI operations produced 17 distinct slots.
- [x] Test independent frame scheduling and pointer routing with two Wayland test clients.

### Local Android measurements at `b15e8cc`

- [x] Boot one, two and four Android 13 guests on CachyOS. Verify AMD rendering, DMA-BUF imports and sequential shutdown. Record [RAM, CPU, GPU and VRAM measurements](benchmarks/2026-12-12-cachyos.md) for the launcher and an animated screensaver.
- [ ] Resolve incomplete CPU accounting. During the four-guest test, most Android processes ran in UID cgroups outside the instance groups. Check CPU and memory limits and freeze coverage against the complete guest process set.
- [ ] Test sustained gameplay, input and audio. The offline measurements cover Android and the grid compositor.

### Epic Seven playtest

- [x] Compare the [Epic Seven title screen and tutorial battle with Eco on and off](benchmarks/2026-12-12-epic7.md) using one, two and four guests. Record guest presentation rates separately from host callback scheduling.
- [x] Verify [guest-side pacing and separate Epic Seven guest logins](benchmarks/2026-12-12-epic7-retest.md) on Android 13 using one patched template. Retest the tutorial prompt with one, two and four guests.
- [ ] Repeat during sustained gameplay. Check audio and focus during a fight, after a compositor crash and with other Android versions.
- [ ] Handle closed log pipes without interrupting lifecycle operations. A lost terminal output stream caused a start to remain in `Starting` until cleanup. Reproduce this with a disposable daemon and test both start and stop.
- [ ] Repeat with a newly captured pre-login template. Verify profile persistence and disk growth across a full game patch and rebase. The live test used an older sanitized template with first-boot isolation.

### Limits to check before the first alpha

- Stop all instances before restarting the daemon. A restarted daemon cannot take ownership of orphaned containers yet.
- Check host networking before and after the session. Shared base-image mounts, the bridge, firewall rules and DHCP service can remain after the last instance stops. Record a tested cleanup procedure on a disposable host.
- Test audio after clients connect in a different order. Audio focus still uses stream order. Run real measurements before making capacity or performance claims.
- Verify that the desktop user's permissions work with the privileged service, including Wayland and audio bind mounts. Offline file guards rely on locally visible mounts. Avoid concurrent storage changes from a separate mount namespace.

## Local stabilization • work packages for v0.1.0

### A. Daemon access and request validation

- Limit the local RPC socket to the intended desktop user and root. Verify peer credentials before reading requests. Keep PolicyKit startup and the system service usable.
- Validate identifiers, resource settings and permitted socket locations at the daemon boundary. Bound request size and handle stale sockets without disrupting a running daemon.
- Check valid and invalid requests, peer selection, socket permissions and duplicate startup without touching a real installation. Document which users can control the privileged service.

### B. Instance and template storage

- Stage copies on the target filesystem. Publish a clone only after all layers copy successfully. Keep the old template intact on any failed replacement.
- Reject captures from derived instances until merged capture is supported. Match exact package names on rebase and constrain destructive paths. Report identity cleanup failures honestly.
- Cover all four regressions with temporary fixtures. Simulate a failed copy, a failed overwrite, a derived capture and two packages with a shared name prefix. Verify original data and manifests after failures.

### C. Container lifecycle and accounting

- Serialize competing operations on the same instance and reserve network slots. Keep ownership through shutdown. Clean up after failed starts and unexpected exits.
- Collect PSS in one process scan per list request, outside the registry lock. Keep a fallback when a process exits during sampling.
- Test lifecycle transitions, rollback and accounting using simulated resources. On a disposable host, repeat concurrent starts, failed boots, freeze, thaw and stop. Check that mounts, cgroups and network devices return to baseline.

### D. Compositor and input

- Key frame scheduling by Wayland object identity. Evict old state on disconnect. Test two clients using the same numeric protocol ID.
- Use the actual surface geometry consistently for rendering, pointer input, touch and synchronized gestures. Check landscape, portrait, letterboxing and mixed resolutions.

### E. Launcher and CLI

- Surface daemon errors and count only confirmed successes. Block destructive operations on active instances or when state is ambiguous. Keep the CLI and desktop behaviour consistent.
- Make the documented CLI launch workflow attach to the intended compositor. Test error handling and selection of the Wayland socket with temporary fixtures.

## Local playtesting and release rehearsal

- [ ] Repeat the integration checks below from a clean checkout. Build with `cargo build --release --workspace --locked` and follow the README using a fresh data directory.
- [ ] Create one Android instance, boot it, interact with it, stop it and start it again. Verify that data persists. Record the kernel, GPU, image version and commands.
- [ ] Run two instances together. Switch focus, exercise Eco mode, check audio and touch routing, then close one instance and keep using the other. Record four-instance results separately when tested.
- [ ] Capture a stopped test instance and start two independent derivatives. Verify their writes stay separate and the original template survives a failed update.
- [ ] Verify daemon access restrictions and shutdown cleanup on a disposable setup. Record the host changes the daemon makes, recovery instructions and limitations of account cleanup.
- [ ] Review the tracked files and history for private data and third-party binaries. Confirm the repository URL, licenses, dependencies and known issues before publishing. Keep the release local if a data-loss or access-control issue remains open.

## Versioning after the first public alpha

- **v0.1.0** is the first planned GitHub release. Mark it as a pre-release on GitHub and describe the tested setup and remaining limitations.
- **v0.1.x** patches follow only when a fix is ready. Keep instance data and configuration compatible and add a regression test for each bug.
- **v0.2.0** is reserved for a later feature milestone. Choose its scope after feedback from the 0.1 series. Document migrations before changing stored data.

## Backlog without target versions

Pick one improvement at a time based on measurements and user reports.

### Performance and diagnostics

1. Measure the same scene with one, two and four instances. Record frame times (median and p95), callbacks, CPU, PSS and available GPU counters for focused, Eco and minimized windows. Retain the measurement setup alongside results.
2. Replace fixed compositor sleeps with wakeups driven by input, display events and frame deadlines. Confirm idle CPU improves without delaying input. Verify the per-instance FPS setting reaches the scheduler and distinguish rendered frames from callback counts.
3. Route audio by stable instance association. Verify focus after out-of-order startup, reconnect and stream replacement. Keep mute state consistent.
4. Verify image downloads against trusted digests before extraction, preserve the last working installation and show actionable progress and errors. Test interrupted and corrupt downloads.

### Gaming controls

Build a profile editor with draggable tap, swipe and WASD controls. Add controller support, individual frame limits, fullscreen, monitor selection and APK drop with a visible destination. Test profile persistence, unplugging a controller and releasing held input on focus loss.

### Multi-instance operations

Extend [saved groups](README.md#saved-groups) with configurable launch delays, selective input sync and restart limits. Introduce snapshots with a tested restore path. Show previews, logs, measured performance and actual storage use. Include German UI strings. Validate recovery with an interrupted group launch and a snapshot restore on test data.

### Distribution

Prepare reproducible Arch packaging, clean install and rollback tests, signed update metadata and an opt-in update flow. Verify an upgrade preserves instances, templates and profiles. Treat publication and host installation as separate operations.

## Integration checks

Run these commands from the workspace root before marking a milestone ready.

```fish
cargo build --workspace --locked
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo fmt --all -- --check
```

Record which checks ran on fixtures and which ran with Android. Keep privileged tests separate from routine builds. Do not infer frame rate, isolation or capacity from the host diagnostics alone.
