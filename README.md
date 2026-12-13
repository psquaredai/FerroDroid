# FerroDroid

Run several Android 13 instances side by side in one Wayland window on Linux. Install and patch a game once, then create guests that share the game files and keep their own changes. Click a tile to focus it, switch to a single view, or mirror touch gestures across the grid.

**Experimental · Linux x86_64 · Rust · [GPLv3](LICENSE) · [Roadmap to v0.1.0](ROADMAP.md)**

[Quick start](#quick-start) · [Saved groups](#saved-groups) · [Shared templates](#shared-templates) · [Controls](#controls) · [Benchmarks](#benchmarks) · [Known limits](#known-limits)

![FerroDroid Home with four 720p guests selected for a grid launch](docs/images/launcher.png)

*The desktop launcher with four test profiles selected. The cards use cover art. Android opens in a separate display window.*

> [!WARNING]
> Use a test machine and disposable profiles for the first run. The container daemon runs as root. Starting Android can enable IPv4 forwarding, create the `ferro0` bridge, change firewall rules and start a DHCP/DNS service. Some changes can remain after shutdown. [Review the known limits](#known-limits) before starting the engine.

## Quick start

The [tested setup](benchmarks/2026-12-12-cachyos.md) used CachyOS, KDE Wayland, an AMD Radeon RX 9070 XT and Mesa. FerroDroid runs containers on the host kernel. KVM is optional.

| Component | What you need |
| --- | --- |
| Host | Linux x86_64 with BinderFS, OverlayFS, namespaces, cgroups v2 and a GPU render node |
| Build | Recent stable Rust with Edition 2024 support, Cargo, a C toolchain, pkg-config and the [native graphics libraries used in CI](.github/workflows/ci.yml) |
| Downloads and containers | `curl`, `unzip`, `ip`, `iptables`, `dnsmasq`, `mount`, `nsenter` and a PolicyKit agent with `pkexec` |
| Desktop integration | Wayland, Mesa, `wl-paste` for clipboard input and a PulseAudio-compatible server with `pactl` for audio routing |

<details>
<summary>Package names for Arch and CachyOS</summary>

For the build, check for `base-devel`, `rust` (or a current rustup toolchain), `wayland`, `mesa`, `libdrm`, `libxkbcommon`, `libinput` and `seatd`. For runtime tools, check for `curl`, `unzip`, `iproute2`, an iptables provider, `dnsmasq`, `util-linux`, `polkit`, `wl-clipboard` and `libpulse`. If you use PipeWire, check that its PulseAudio compatibility service is running.

</details>

### Build and check the host

Run these commands as your desktop user. If you already have a checkout, start in its root directory and skip the first two lines. Keep the three executables together so the launcher can find the CLI and daemon.

```fish
git clone https://github.com/psquaredai/FerroDroid.git
cd FerroDroid
cargo build --release --workspace --locked
./target/release/ferrodroid doctor
```

Check any `[FAIL]` entries before continuing. The report lists the data directory and daemon socket. Its RAM-based estimate cannot predict how many copies of a game will run.

### Start one instance

```fish
./target/release/ferrodroid-ui
```

1. In **Quick Setup**, choose **Download GAPPS** for Google Play or **Vanilla** for an image without Google apps. FerroDroid checks the system and vendor ZIPs against the sizes and SHA-256 digests in the [Waydroid OTA metadata](https://github.com/waydroid/waydroid/blob/main/tools/helpers/images.py) before extraction.
2. For ARM games, install **Houdini** or **libndk**. FerroDroid checks each archive against a [pinned size and SHA-256 digest](crates/ferrodroid-images/src/downloader.rs). Match the ARM64 engine in the instance settings to the installed bridge.
3. Choose **Create Instance**, give it a name and leave **Game Template** on **None (Standalone)**. Start with one guest at 1280 × 720.
4. If the engine is offline, click **Start engine** and review the PolicyKit prompt. With the optional [systemd setup](#optional-systemd-setup), opening the launcher starts the engine on demand. When **Engine online** appears, choose **Launch** next to your guest in **Instances**. The launcher opens the display and starts Android.
5. Check that Android responds to clicks and drags. Click **Stop** in **Instances** before closing the display. Start it again to check that your changes persist.

### Updating images

An interrupted download can resume on the next attempt. An update needs enough free space for the installed image, the downloaded archives and the replacement files. FerroDroid stages the replacement pair before switching both images and their manifest together. If an update is interrupted during the switch, retry with the same name to recover the previous pair.

Stop guests before replacing a translation layer. Shared image mounts can persist after the last guest stops. If an image is still mounted, use a different name with `ferrodroid image download --name` or retry after a reboot. Keep the launcher and daemon in the same mount namespace. Only import local images from a trusted source. The downloader checks archives during installation and does not recheck installed files on every boot.

## Saved groups

In **Instances**, click **Clear**, select the rows you want and choose **Save group**. Name the group and save it. On **Home**, use the arrow next to the group name to switch groups or select the first 1, 2, 4 or 8 guests. Quick selection prioritizes guests created from templates.

- Click a card to include or skip a guest for the next launch. **Launch** counts only checked, stopped guests. Use the card’s **…** menu for individual controls.
- **Edit group** changes the saved membership. Removing a group keeps its instances. Missing guests stay visible until you remove them from the group.
- **View all** opens the full list with state and RAM usage. **Manage** opens the shared template. **Settings** contains display defaults, images and diagnostics.

The launcher remembers groups and the last selection in `launcher-groups.toml` under the data root reported by `ferrodroid doctor`. Group names and membership stay on your machine.

## Shared templates

A template is a read-only copy of a stopped instance’s Android `/data`. OverlayFS gives each new guest a writable layer. Unchanged game assets stay shared. Updates, caches and saves written inside a guest use additional disk space.

1. Install and patch the game in a standalone instance. Stop it **before signing in**.
2. Open **Templates → Capture template**, select the stopped instance and give the template a name.
3. Choose **Create guests…**. Review the prefix and count in the creation form, then click **Create**.
4. In **Instances**, clear the selection, select the new guests and click **Launch**. Leave **F8** sync off while signing in. Check each guest’s account separately.

> [!IMPORTANT]
> Cleanup removes selected Android identifiers and known Epic Seven profile files. Other apps or login providers may retain sessions. Full clones and captures with `--keep-accounts` can copy logins. Keep the original data until you have verified access to each profile.

Capture requires a standalone source. Stop all dependent guests before updating a template. A template with dependent instances cannot be deleted, even when they are stopped.

If capture stops during replacement, the next template lookup or guest start can restore a single complete previous version. If several versions could be valid, FerroDroid stops and leaves them in place. Keep a backup of the entire data directory before updating. Hidden staging and retired directories can occupy disk space and may contain private data.

Rebase keeps guest-only files and general app saves. It refreshes selected packages, matching OBB files and Epic Seven resources when the template provides replacements. A full guest clone still copies account data. Use a pre-login template for separate accounts.

<details>
<summary>Fish CLI walkthrough for a fresh four-guest setup</summary>

This example uses the default data directory and runtime socket, a running engine and unused names. Skip downloads you already completed in the launcher. If you use a custom data directory, replace the path in the capture command with the **Data Root** from `ferrodroid doctor`. PolicyKit clears environment variables.

```fish
set -gx PATH "$PWD/target/release" $PATH
ferrodroid ping
ferrodroid image download --name lineage-20-gapps-x86_64 --channel gapps
ferrodroid image install-arm64 --engine houdini
ferrodroid instance create master --image lineage-20-gapps-x86_64
```

If the display is closed, start it once and wait for its window to appear. Keep the terminal open throughout the session.

```fish
ferrodroid compositor &
```

```fish
ferrodroid instance start master
```

Install and patch the game in Android. Before signing in, stop the instance and wait for a successful shutdown.

```fish
ferrodroid instance stop master
```

Capture the template, then create four profiles. Check that each command succeeds before continuing.

```fish
pkexec (command -s ferrodroid) --data-dir "$HOME/.local/share/ferrodroid" template capture game-base --from master
ferrodroid instance create guest --count 4 --image lineage-20-gapps-x86_64 --template game-base
for i in 1 2 3 4
    ferrodroid instance start "guest-$i" || break
end
```

When finished, stop the guests before closing the compositor.

```fish
for i in 1 2 3 4
    ferrodroid instance stop "guest-$i"
end
```

The default display socket is `$XDG_RUNTIME_DIR/ferrodroid-0`. Use `ferrodroid compositor --socket-name NAME` with `ferrodroid instance start ID --compositor NAME`, or use `--headless` to start without a display.

</details>

## Controls

Use these shortcuts in the **Android display window**. Its title shows the current modes.

| Key | Action |
| --- | --- |
| **F7** | Cycle audio between the focused tile, all tiles and mute |
| **F8** | Mirror touch gestures across tiles or return to individual input |
| **F9** | Switch between the grid and the focused tile |
| **F10** | Toggle Eco mode for background tiles. The default target is 10 FPS |
| **F11** | Toggle the built-in action RPG keymap. Turn it off for typing |
| **Ctrl+V** | Type clipboard text into the focused Android field using the host keyboard layout |

## Benchmarks

In a [local Epic Seven test](benchmarks/2026-12-12-epic7-retest.md), four guests shared one patched installation. After an Android restart, the game showed four distinct player IDs. The comparison below covers **40 seconds per mode at the same tutorial dialogue** on a Ryzen 7 9800X3D and Radeon RX 9070 XT.

| Four guests at 1280 × 720 | Focused FPS | Each background guest | CPU share of host | GPU graphics time |
| --- | ---: | ---: | ---: | ---: |
| Eco off | 60 | 60 FPS | 6.67% | 6.42% |
| Eco on | 60 | 10 FPS | 3.25% | 2.70% |

FPS counts presentations, including repeated frames. The test excluded desktop audio and sustained combat. It did not establish a RAM saving.

A separate eight-guest check used **16.15 GiB** of allocated storage including Android, the ARM bridge and the shared game template. Four guests had signed in and four remained at login. The setup master and later patches were excluded. [Storage breakdown and test conditions](benchmarks/2026-12-12-epic7-retest.md) · [Raw measurements](benchmarks/2026-12-12-epic7-retest.csv) · [Android idle and animation tests](benchmarks/2026-12-12-cachyos.md)

## Known limits

- **Shutdown and recovery.** Stop all instances before restarting the daemon. If the engine restarts with a guest still active, follow the [recovery steps](#recovering-after-an-engine-restart).
- **Host networking.** After the last guest stops, the daemon tries to release the network resources it created. Ownership tracking lasts for one daemon session. Crashes, unknown bridge ports or failed cleanup can leave resources behind. Other services may rely on forwarding. Firewall setup needs the iptables comment extension.
- **Resource controls.** Older builds let Android processes leave the instance cgroup. A crash loop created tens of thousands of Android crash handlers on one host. The new containment checks still need real Android testing. Start with one disposable guest and [watch its task count](#monitoring-guest-resources).
- **Display and audio.** Guest-side Eco pacing depends on the Android build. After a compositor crash, a frame cap may persist until the guest restarts. Audio focus depends on stream order. Without a usable host audio socket, Android starts with silent audio.
- **Host access.** Keep the data directory private. Anyone with daemon access can start containers and run commands as root inside them. Use only trusted images. Avoid changing storage from a second mount namespace while guests are active.

See the [roadmap](ROADMAP.md) for alpha blockers, playtests and planned features.

### Monitoring guest resources

The engine gives each new guest a cgroup namespace and a provisional limit of **8,192 tasks**, including threads. Startup requires the task limit and any configured hard memory limit to match the kernel's values. CPU quota and soft memory limit mismatches produce warnings. The task budget applies to one guest. Several guests can still exhaust host resources.

Hover over a guest card or instance row to see its limits, current tasks and any warnings. The launcher warns at 90% of the task budget. If the count keeps climbing, save progress and stop the guest normally. Check the engine version if the details are missing. Rebuilding the project leaves an installed service unchanged.

The CLI reports these values under `metrics.coverage` in `ferrodroid instance status guest-1`. When `cgroup_complete` is false, cgroup CPU time and limits may miss some processes. A partial RAM reading is marked with an asterisk. Freeze requires a complete membership check. If the launcher shows **Partial freeze**, use **Resume** and review the warnings before continuing.

### Recovering after an engine restart

1. In **Instances**, select **Recovery** next to the affected guest. From the CLI, run `ferrodroid instance status guest-1` with your own guest ID and read the `recovery` field. The daemon blocks conflicting operations when it detects a guest from an earlier session.
2. Save progress in any responsive guest. Stop the guests the current engine still controls. Leave guest files, templates and ownership records intact.
3. When you can safely restart the host, reboot and check the guest status again. The default runtime directory is temporary. If recovery is still required, keep the data intact and report the redacted status and engine logs.

If the engine is offline, FerroDroid checks for ownership records, populated guest cgroups and mounted storage before changing a guest's storage or replacing a template. If a check fails or the engine gives an ambiguous answer, start the engine under the intended account and check the guest status before retrying. Keep the private lifecycle directory intact.

Guests started by older builds may have no ownership record. Check that all guests have stopped before upgrading the installed daemon.

## How it fits together

The [launcher](crates/ferrodroid-ui) and [CLI](crates/ferrodroid-cli) run as your desktop user. The [Smithay compositor](crates/ferrodroid-compositor) receives guest surfaces over Wayland, imports DMA-BUFs and routes [input](crates/ferrodroid-input). The [image store](crates/ferrodroid-images) manages images, templates and writable layers.

The [daemon](crates/ferrodroid-daemon) handles mounts, namespaces, networking and container lifecycle. Clients use the [shared protocol](crates/ferrodroid-core) over `/run/ferrodroid/daemon.sock`. The socket uses mode `0600`. The daemon checks peer credentials and allows root and the configured desktop user.

## Optional systemd setup

By default, the launcher requests PolicyKit authorization when you start the engine. On a personal Linux machine, you can instead install [a private socket](contrib/ferrodroidd.socket) and [a system service](contrib/ferrodroidd.service). The first client connection starts the privileged daemon. This includes the launcher's automatic status check. The daemon stays available after the launcher closes. Android guests still require a separate launch action.

> [!IMPORTANT]
> This grants persistent access to the privileged engine to processes running under **one desktop UID** and root. Only enable it for a trusted account. Installation needs administrator authorization. Template capture still requests separate authorization.

Build the release binaries first. Review [the installer](contrib/systemd.sh), then run these commands from the repository root as the desktop user who will control the engine. The first command checks the units without installing anything.

```fish
bash contrib/systemd.sh check
bash contrib/systemd.sh install
```

The installer pins the desktop UID and data root and uses the default runtime directory. It copies the daemon to `/usr/local/libexec/ferrodroidd` and the two units to `/etc/systemd/system`. All three installed files belong to root. It enables the socket for future boots. If a standalone daemon already owns the socket, it leaves that session alone. Stop guests normally before your next reboot. Otherwise the socket starts immediately.

After activation, check the socket and trigger a connection as your desktop user. The service may be inactive before the first connection.

```fish
systemctl is-enabled ferrodroidd.socket
systemctl is-active ferrodroidd.socket
./target/release/ferrodroid ping
systemctl is-active ferrodroidd.service
```

A rebuild leaves the installed daemon unchanged. To remove or replace it, stop all guests, close all clients, then stop both units together and run the removal script. This keeps your Android data. For an update, rebuild and repeat the installation.

```fish
sudo systemctl stop ferrodroidd.socket ferrodroidd.service
bash contrib/systemd.sh remove
```

## Development

Run the [workspace checks](ROADMAP.md#integration-checks) before submitting changes. Keep custom `FERRODROID_DATA` and `FERRODROID_RUNTIME` directories outside the checkout. Review `git diff --cached` before committing.

For a bug report, include the commit, kernel, GPU, desktop session, image, steps to reproduce and expected behavior. Remove account IDs, tokens and personal paths from logs and screenshots. Keep guest data and templates private.

## License

Copyright © 2026 FerroDroid Contributors.

You can redistribute and modify FerroDroid under the [GNU General Public License, version 3 only](LICENSE) (`GPL-3.0-only`). FerroDroid comes without any warranty, including the implied warranties of merchantability and fitness for a particular purpose.

Third-party dependencies retain their own licenses. Android images, Google apps, games and ARM translation binaries are obtained separately and remain subject to their own licenses.
