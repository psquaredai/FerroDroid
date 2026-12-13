# FerroDroid roadmap

**Next milestone: v0.1.0, the first public alpha.** Start with the blockers below. Keep the release on hold while a known issue can expose accounts, lose data or leave the host in an unsafe state.

## 1. Fix before the alpha

- [x] **Protect guest profiles in storage tests.** Recover interrupted template swaps on lookup and boot, reject ambiguous backups and preserve sign-ins and guest-only assets during rebase.
- [ ] **Verify with Android.** Capture a fresh pre-login template, patch the game, rebase two guests and restart them. Check separate saves and sign-ins after the APK path changes. Measure space used by retired versions and staging directories.
- [x] **Handle lost logs and daemon restarts in tests.** Close the log stream during start and stop, simulate a restart with a live guest, block conflicting operations and show [recovery guidance](README.md#recovering-after-an-engine-restart).
- [ ] **Verify recovery on a disposable host.** Restart the systemd service during a guest session. Check ownership records, reported state and the recovery procedure. Test older guests without records.
- [x] **Track network ownership in simulated tests.** Roll back failed setup, protect other guests and preserve foreign links, firewall rules and DHCP services.
- [ ] **Verify host cleanup.** Compare mounts, cgroups, interfaces, forwarding, firewall rules and DHCP before launch and after a failed boot or final stop. Test iptables-legacy and nft, simultaneous services and a daemon crash.
- [x] **Guard offline storage and service removal in tests.** Refuse changes when ownership or guest state cannot be checked. Test socket permissions and simulate installer failures without root.
- [ ] **Check privileged access.** Test PolicyKit and systemd activation with the intended user and a second account. Verify socket permissions, Wayland and audio access, reboot, upgrade and removal. Confirm that offline checks work with records owned by root.
- [x] **Verify downloads in offline tests.** Check sizes, SHA-256 digests and ZIP layouts. Test interrupted transfers, failed extraction, rollback, mounted layers and a concurrent guest start.
- [ ] **Verify real installations.** Download both Waydroid channels and both ARM translation layers on a disposable host. Interrupt and resume a transfer. Verify rollback and confirm that the next boot uses the new image pair. Test low disk space and filesystems without rename exchange.
- [x] **Test resource containment with simulated guests.** Require a cgroup namespace and a task budget, check hard memory limits and report incomplete process coverage. Test freeze rollback, resume and helper startup failures.
- [x] **Exercise overload protection in simulations.** Check task growth, crash loops and refused forks. Pause only the affected guest, show the reason in the launcher and keep manual recovery available. Halt batch starts when host RAM runs low.
- [ ] **Calibrate [overload protection](README.md#monitoring-guest-resources).** Compare normal Android boots and Epic Seven sessions with one, two and four guests on a disposable host. Check for false alarms during game updates and loading. Verify the low-memory refusal and recovery from an automatic pause with controlled inputs, without exhausting the host.
- [ ] **Check resource limits on a disposable host.** Boot one guest and confirm every Android child cgroup, shell command and helper stays in the instance subtree. Check CPU, RAM, task counts, freeze and thaw against the full guest process list. Measure normal peaks before tuning the 8,192-task budget. Investigate Android camera and media crash loops and assess a combined budget before testing groups.

## 2. Test the release candidate

- [ ] Follow the [quick start](README.md#quick-start) from a fresh clone with disposable data. Boot one guest twice and verify persistence. Record the kernel, GPU, desktop and image version.
- [ ] Start a saved group of two, then four. Interrupt one launch, retry it and stop one guest while the others keep running. Check status and error messages in both the launcher and CLI.
- [ ] Test touch, drag, keyboard focus and input sync in portrait, landscape and mixed resolutions. Check that switching focus releases held input.
- [ ] Match audio streams to guests across different startup orders and reconnects. Verify mute and focus during a fight.
- [ ] Repeat the [Eco comparison](benchmarks/2026-12-12-epic7-retest.md) during sustained gameplay with one, two and four guests. Record guest frame times, CPU, PSS and GPU use. Verify frame caps reset after a compositor crash.
- [ ] Document recovery steps, remaining limits and the tested setup. Check the release files, history, screenshots and logs for personal data, credentials and third-party binaries.
- [ ] Run the [integration checks](#integration-checks), confirm GitHub CI passes and review the results before tagging `v0.1.0` as a pre-release.

## 3. After the alpha

- [ ] Add snapshots and test restoring a guest after an interrupted update.
- [ ] Add launch delays, per-guest input sync, restart limits and disk usage to saved groups.
- [ ] Add a keymap editor, controller support, APK drag-and-drop, fullscreen and monitor selection.
- [ ] Measure idle CPU use, replace polling with event-driven wakeups and verify per-guest FPS settings.
- [ ] Test other GPUs and Android builds. Publish comparable results alongside the [CachyOS baseline](benchmarks/2026-12-12-cachyos.md).
- [ ] Add German launcher translations and a diagnostic export that removes personal data.
- [ ] Package for Arch and CachyOS. Test clean installation, signed updates and rollback without losing profiles.

## Integration checks

```fish
cargo fmt --all -- --check
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo build --release --workspace --locked
bash contrib/systemd-test.sh
bash contrib/systemd.sh check
```

Record real Android tests separately from automated checks. Use disposable profiles and a test machine for privileged tests.
