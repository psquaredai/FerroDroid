# FerroDroid roadmap

**Next milestone: v0.1.0, the first public alpha.** Start with the blockers below. Keep the release on hold while a known issue can expose accounts, lose data or leave the host in an unsafe state.

## 1. Fix before the alpha

- [ ] **Protect guest profiles.** Capture a fresh template before login. Patch the game, rebase two guests and restart them. Verify separate sign-ins and saves. Interrupt the update and confirm the old template still works.
- [ ] **Recover from daemon failures.** Close the log pipe during start and stop. Restart the daemon with a live guest. Recover ownership or block conflicting operations and show a safe recovery procedure in the launcher and CLI.
- [ ] **Clean up host changes.** Compare mounts, cgroups, network interfaces, forwarding, firewall rules and DHCP before launch and after a failed boot or final stop. Remove only resources created by FerroDroid.
- [ ] **Check privileged access.** Test PolicyKit and systemd activation with the intended user and a second account. Verify socket permissions, Wayland and audio access, reboot, upgrade and removal. Block offline storage changes when guest state is uncertain.
- [ ] **Verify downloads.** Check images and translation packages against trusted digests before extraction. A corrupt or interrupted download must leave the working installation intact.
- [ ] **Check resource limits.** Track Android processes that move outside the guest cgroup. Verify CPU and memory accounting, freeze and thaw against the full guest process list.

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
bash contrib/systemd.sh check
```

Record real Android tests separately from automated checks. Use disposable profiles and a test machine for privileged tests.
