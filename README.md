# FerroDroid

FerroDroid runs Android 13 instances in a shared grid or in separate desktop windows on x86_64 Linux. In the grid, click a tile to control it. Press **F9** to switch between that tile and the full grid.

You can install a game once, patch it and save the installation as a [template](#shared-templates) before signing in. Instances created from that template share the game files and keep their own changes.

In [one Epic Seven test](#disk-space), four instances shared a 9.54 GiB template. At the tutorial screen, each instance used about 472 MiB of additional disk space.

> [!WARNING]
> **FerroDroid is experimental.** Use a test machine and disposable profiles. The daemon runs as root. Starting Android can enable IPv4 forwarding, create the `ferro0` bridge, change firewall rules and start a DHCP/DNS service. Some changes can persist after shutdown. Read the [known limits](#known-limits) before starting the engine.

[Quick start](#quick-start) · [Controls](#controls) · [Saved groups](#saved-groups) · [Benchmarks](#benchmarks) · [Roadmap to v0.1.0](ROADMAP.md) · [GPLv3](LICENSE)

![FerroDroid launcher with four 720p profiles selected](docs/images/launcher.png)

*The four profiles are stopped here. Once they start, hover over a live preview to enlarge it. The Android grid opens in a separate window.*

## Quick start

Android runs in containers that share your Linux kernel. KVM is optional. The [test machine](benchmarks/2026-12-12-cachyos.md) ran CachyOS with KDE Wayland, Mesa and a Radeon RX 9070 XT.

| Component | What you need |
| --- | --- |
| Host | Linux x86_64 with BinderFS, OverlayFS, namespaces, cgroups v2 and a GPU render node |
| Build | Recent stable Rust with Edition 2024 support, Cargo, a C toolchain, pkg-config and the [native graphics libraries used in CI](.github/workflows/ci.yml) |
| Downloads and containers | `curl`, `unzip`, `ip`, `iptables`, `dnsmasq`, `mount`, `nsenter` and a PolicyKit agent with `pkexec` |
| Desktop integration | Wayland, Mesa, `wl-paste` for clipboard input and a PulseAudio-compatible server with `pactl` for audio routing |

<details>
<summary>Package names for Arch and CachyOS</summary>

For the build, check for `base-devel`, `rust` (or a current rustup toolchain), `wayland`, `mesa`, `libdrm`, `libxkbcommon`, `libinput`, `dbus` and `seatd`. For runtime tools, check for `curl`, `unzip`, `iproute2`, an iptables provider, `dnsmasq`, `util-linux`, `polkit`, `wl-clipboard` and `libpulse`. If you use PipeWire, check that its PulseAudio compatibility service is running.

</details>

### Build and check the host

Run these commands as your desktop user. If you already have a checkout, run the last two commands from the repository root.

```fish
git clone https://github.com/psquaredai/FerroDroid.git
cd FerroDroid
cargo build --release --workspace --locked
./target/release/ferrodroid doctor
```

Resolve any `[FAIL]` entries before continuing. The instance count in the report is a rough estimate based on free RAM. A game can use much more memory than an idle Android guest.

Keep all three binaries in `target/release` together so the launcher can find the CLI and daemon.

### Start one instance

```fish
./target/release/ferrodroid-ui
```

1. In **Quick launch**, choose **Download GApps** for Google Play or **Download Vanilla** for Android without Google apps.
2. If your game needs ARM translation, choose **Install Houdini** or **Install libndk**. You can skip this step for x86 apps.
3. Click **Create instance**. Give the instance a name, select **1280 × 720** and leave **Game template** on **Standalone**. If you installed libndk, select **libndk** under **ARM translation**. Click **Create**.
4. If the engine is offline, click **Start engine** and review the PolicyKit prompt. The [optional systemd service](#optional-systemd-setup) starts the engine on demand.
5. Once you see **Engine online**, open **All instances** and click **Launch** next to your instance. Android opens in a separate window.

Try dragging down the Android notification shade. Change a setting, then click **Stop** in **All instances** before closing the display. Start the instance again and check that Android kept the setting. [Watch the task count](#monitoring-guest-resources) during this first run.

### Updating images

<details>
<summary>Download verification and recovery after an interrupted update</summary>

The [downloader](crates/ferrodroid-images/src/downloader.rs) checks the size and SHA-256 digest of each archive before extraction. It uses [Waydroid OTA metadata](https://github.com/waydroid/OTA) for the system and vendor images and pinned values for the ARM translation layers. These checks run at installation time. Only import local images from a trusted source.

Downloads can resume after an interruption. Allow space for the current images, the ZIP files and the replacement images. FerroDroid prepares both images before switching them and their manifest together. If the switch fails halfway through, retry with the same image name to recover the previous pair.

Stop all guests before replacing a translation layer. Shared images may stay mounted after the last guest stops. If an image is still mounted, use a different name with `ferrodroid image download --name` or retry after a reboot. Keep the launcher and daemon in the same mount namespace.

</details>

## Separate windows

Select **Separate windows** in **Quick launch**, **Game library**, **All instances** or **Settings** before starting profiles. Each profile opens in its own window with its ID in the title. The launcher remembers this choice. Clear it to start profiles in the shared display again. Running guests keep their current display until you stop and relaunch them.

On KDE Plasma 6, move and resize the windows normally. A temporary KWin script tracks each profile window and saves its monitor, position and size under `$FERRODROID_DATA/windows/<id>.json` (by default `~/.local/share/ferrodroid/windows/`). If a monitor is missing, the window opens within the available desktop. On other desktops or when KWin scripting is unavailable, the desktop chooses placement.

**F6**, **F11** and **Ctrl+V** work in each window. **F7** through **F10** control the shared display only. Separate windows have independent input.

## Controls

- **Minimize** leaves Android and the game running.
- **Close (X) on a separate window** stops that profile through the engine and closes its window. Save your progress first.
- **Close (X) on the shared display** lists the profiles in that window. Choose **Stop and close** to stop them, or **Cancel** to keep playing. This also applies in the F9 single view. Other windows stay open. An empty display closes immediately.

The confirmation dialog uses `kdialog` or `zenity`. If neither is installed, use **Stop** in the launcher. If shutdown fails, the window stays open. Check the remaining profiles in **All instances** before retrying.

If the compositor process exits unexpectedly, stop the affected guests and start them again with a fresh display. Reopening the window alone cannot reconnect their mounted Wayland sockets.

Click a tile in the **shared Android display window** to focus it. The title bar shows which modes are on. Before entering account details, check that it says `Sync: OFF`.

| Key | Action |
| --- | --- |
| **F6** | Open template capture for the focused standalone instance |
| **F7** | Cycle audio between the focused tile, all tiles and mute |
| **F8** | Mirror touch gestures across tiles or return to individual input |
| **F9** | Switch between the grid and the focused tile |
| **F10** | Toggle Eco mode. It starts off. When enabled, it limits background tiles to 10 FPS by default |
| **F11** | Toggle the built-in action RPG keymap. Turn it off for typing |
| **Ctrl+V** | Type clipboard text into the focused Android field using the host keyboard layout |

## Saved groups

A group remembers which instances you want to launch together. In **All instances**, click **Clear**, select the rows you want and choose **Save group**. Give the group a name and save it.

Pick a saved group in the sidebar. For a one-off selection, use the arrow next to **Quick launch**. The shortcuts for 1, 2, 4 or 8 guests select instances created from templates first.

- Click a row to include or skip that guest for this launch. **Launch** counts only selected guests that are stopped. The **…** menu controls a single guest.
- **Edit group** changes the saved list. Deleting a group leaves its instances intact. If an instance goes missing, its row stays in the group until you remove it.
- **All instances** lists every instance, its state, RAM and disk use. **Manage** opens the shared template. **Settings** covers display defaults, images and diagnostics.

**Disk usage** follows your selection. Orange counts each shared template once. Blue adds the selected profile directories, including saves, caches and later updates. **Profile disk** shows each profile’s contribution. Android images and ARM translation are separate. The figures estimate allocated blocks, so files that share physical blocks through reflinks can count more than once.

The launcher scans in the background about once a minute. Click **Refresh** to measure again. A dash means the size is unavailable. Protected Android directories require a matching [engine build](#optional-systemd-setup). If a measurement is missing, the launcher shows a message in place of the total.

Turn off **Live previews** for a compact list. Previews require the matching FerroDroid compositor. If you upgraded while a display was open, stop your guests and reopen the display to use the new build.

The launcher saves groups and your last selection in `launcher-groups.toml` under the **Data Root** shown by `ferrodroid doctor`.

## Shared templates

A template is a read-only copy of a stopped instance’s Android `/data` directory. OverlayFS gives each new guest a writable layer for its saves, caches and updates. If a guest patches a large file, its own copy can take up considerable space.

> [!IMPORTANT]
> **Capture the template before signing in.** FerroDroid removes selected Android identifiers and known Epic Seven and RAID profile files. Other apps may keep you signed in. Full clones and captures with `--keep-accounts` can copy logins. Keep the original data until you’ve checked access to each profile.

1. Install and patch the game in a standalone instance. Finish the download and save your progress.
2. Press **F6** in the game window or choose **Capture template…** from the instance’s **…** menu. Check the source and name. **Stop & capture template** stops a running source before the PolicyKit prompt. The source stays stopped even if you cancel authorization. For a stopped source, click **Capture template**.
3. Choose **Create profiles…** on the template. Check the name prefix and number of guests, then click **Create** or **Create 4 instances** for a batch of four.
4. In **All instances**, click **Clear**, select the new guests and click **Launch**. Check for `Sync: OFF` in the display title bar before signing in to each guest separately.

### Game library and Google Play

Open **Game library** in the sidebar or start `ferrodroid-ui --library`. Select a game, open **Google Play** and sign in inside the dedicated Android instance with input sync off. Finish installing the game, leave that instance running and click **Import game**. You can also start a standalone instance that already has the game.

Choose **+ Create profiles** on the installer, then **Launch** or **Launch selected**. The shared installer contains only the APKs Android lists for this package. Android installs them into each player's private storage at first launch. In-game downloads and logins are separate. Check the game's terms and entitlement requirements before use.

For updates, patch the app in the source, stop the players on that installation and choose **Update game**. Each profile applies the update the next time it starts through the launcher. Older templates appear separately as **Full capture** and keep their original update workflow. [Library setup and TOML reference](docs/game-profiles.md).

| Game | Profile | Test coverage |
| --- | --- | --- |
| Epic Seven | [epic7](crates/ferrodroid-images/game-profiles/epic7.toml) | Separate IDs observed after Android restart |
| RAID: Shadow Legends | [raid](crates/ferrodroid-images/game-profiles/raid.toml) | Four distinct local game user IDs observed |
| Summoners War: Sky Arena | [summoners-war](crates/ferrodroid-images/game-profiles/summoners-war.toml) | Experimental. Live game launch unverified |

### RAID: Shadow Legends with a full capture

With RAID installed, the launcher suggests `raid-base`. Cleanup removes the local RAID profile, WebView data and dynamic files from the staged copy. It retains the APK, OBBs, Unity bundles, sound packs, bundle metadata and static data recognized in RAID 12. The original instance keeps its data. A later game version may download additional files.

Check one fresh profile for an independent player ID before using more. On a newly captured, cleaned RAID template, **Launch RAID (n)** starts all **n** stopped profiles belonging to that template and opens the game after Android boots. For a smaller selection, use **Game library → RAID** and check the players to launch. Existing profiles keep their current logins.

### Patch a full capture for all its profiles

Keep the original standalone instance for updates. **Update game…** replaces the whole shared Android data template from that source. It works with templates captured with identity cleanup. Keep the source signed out of all accounts.

1. Stop the profiles that use the template and back up your FerroDroid data directory.
2. Open **Templates → Update game… → Launch source**. Install the update in Android, let the game finish downloading its files, then choose **Stop source**.
3. Check the profile list and Android package ID. For Epic Seven, use `com.stove.epic7.google`. Confirm that the download finished and the source is signed out, then click **Update 4 profiles** for a group of four. Approve the PolicyKit prompt.
4. Wait for the result before starting any instances. If the template was published but a profile failed, keep the profiles stopped, fix the reported error and repeat step 3.

The update clears cached data for the selected package and removes profile copies of the APK, matching OBB files, RAID assets and Epic Seven resources when the new template has replacements. Private saves and guest-only resources stay in each profile. Games may still download extra files, especially if they store patches alongside saves. [Testing with real Android profiles](ROADMAP.md#1-fix-before-the-alpha) is still on the pre-alpha checklist.

<details>
<summary>CLI example and recovery</summary>

After patching and stopping the source, the equivalent command for a default installation is

```fish
pkexec "$PWD/target/release/ferrodroid" --data-dir "$HOME/.local/share/ferrodroid" template update epic7-base --from e7-master --package com.stove.epic7.google
```

The command updates all dependent profiles. To check the exact list before applying, repeat `--expect-profile ID` for every expected profile. You can’t delete a template while any instance depends on it, even if that instance is stopped.

If replacement stops halfway through, FerroDroid checks for a complete previous version the next time it looks up the template or starts a guest. If it finds several possible versions, it stops and leaves them in place. Hidden directories from earlier versions and interrupted updates may contain private data and use extra disk space.

</details>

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

## Benchmarks

Four Epic Seven guests ran from the same patched template. After an Android restart, the game showed a different player ID in each tile. An [earlier run](benchmarks/2026-12-12-epic7.md) had shown the same ID in every tile.

### Disk space

The [four-guest measurements](benchmarks/2026-12-12-epic7-retest.md#one-installation-separate-profiles) cover the template and each guest’s writable layer. They exclude Android, the ARM translation layer and the original standalone instance.

A separate eight-guest check included Android and the ARM translation layer. The total came to **16.15 GiB** with four guests signed in and four at the login screen. That count excludes the original standalone instance and later patches.

### Eco mode

**F10** limits the frame rate of background tiles. In this test, four guests waited at the same Epic Seven tutorial dialogue for 40 seconds per mode. The host had a Ryzen 7 9800X3D and a Radeon RX 9070 XT.

| Four guests at 1280 × 720 | Focused FPS | Each background guest | CPU share of host | GPU graphics time |
| --- | ---: | ---: | ---: | ---: |
| Eco off | 60 | 60 FPS | 6.67% | 6.42% |
| Eco on | 60 | 10 FPS | 3.25% | 2.70% |

The FPS figures count frames presented by Android, including repeats. The test excluded combat and desktop audio. RAM use fell over time in both modes, so the results don’t establish a memory saving.

[Method and test conditions](benchmarks/2026-12-12-epic7-retest.md) · [Raw measurements](benchmarks/2026-12-12-epic7-retest.csv) · [Android idle and animation tests](benchmarks/2026-12-12-cachyos.md)

## Known limits

- **Resource limits.** In an older build, Android processes escaped the guest’s cgroup. A crash loop spawned tens of thousands of crash handlers on one host. The new limits still need [testing with Android](ROADMAP.md#1-fix-before-the-alpha). Start with one disposable guest and [watch its task count](#monitoring-guest-resources).
- **Networking.** The daemon tracks the network resources it creates until it exits. It tries to remove them when the last guest stops. A crash, an unfamiliar bridge port or a failed cleanup can leave changes behind. Other services may rely on forwarding. Firewall setup requires the iptables comment extension.
- **Restarts.** Stop all guests before restarting the daemon. If it restarts while a guest is running, follow the [recovery steps](#recovering-after-an-engine-restart).
- **Display and audio.** How well Eco mode limits background frames depends on the Android build. After a compositor crash, a frame cap may persist until the guest restarts. Audio focus depends on the order in which streams open. Android starts silently if it can’t use the host audio socket.
- **Access.** Keep the data directory private. Anyone with daemon access can start containers and run commands as root inside them. Use only trusted images. Avoid changing storage from a second mount namespace while guests are active.

### Monitoring guest resources

Hover over a guest name to see how many of its **8,192 tasks** are in use. Threads count toward this limit. The daemon checks each running guest about every two seconds, even when the launcher is closed.

The task budget limits simultaneous tasks. Android's 32-bit libraries also need thread IDs that fit in 16 bits. On kernels with a private per-namespace `pid_max`, FerroDroid limits the guest PID range to 1–65,535 before Android starts. It compares pinned procfs inodes on the same mount and skips this change when the setting is shared with the host.

- **High load** means the guest is still running. Check the reason and save your progress.
- **Overload protection unavailable** means the daemon cannot monitor this guest. Watch it yourself until monitoring recovers.
- **Auto-paused** means the daemon froze the affected guest. Other guests keep running. Choose **Resume** to continue or **Stop** to shut it down. Unsaved progress may be lost on shutdown. From the CLI, use `ferrodroid instance thaw guest-1` or `ferrodroid instance stop guest-1` with your own ID.
- **Automatic pause failed** means the daemon could not safely confirm a pause. Check the guest status and stop it if the problem persists. The daemon never automatically kills or resumes a guest in response to overload.

If a group launch runs low on host RAM, the launcher skips the remaining guests. Guests already started stay running. Wait until Android finishes booting or free some RAM before retrying.

<details>
<summary>When does FerroDroid intervene?</summary>

Before starting a guest, the daemon checks Linux `MemAvailable`. It leaves 10% of total RAM for the host, with a minimum reserve of 512 MiB and a maximum of 2 GiB. It budgets another 2 GiB per launch, or the configured hard memory limit if lower. Guests still starting or running within 15 seconds of reservation also count toward this estimate. This check cannot predict later demand from games or other programs.

The daemon warns after two samples at 4,096 tasks or one at 7,168. Two consecutive samples at 7,168 or above can trigger a pause. Sustained growth toward the limit, repeated kernel task rejections and bursts of Android crash handlers can trigger earlier action. The daemon also checks for repeated SurfaceFlinger restarts, which can occur after a display disconnect. Two observed replacements in 30 seconds raise a warning and four trigger a pause. Stop and restart that guest if its original display has exited. Brief crash handlers may escape sampling. See the [detection thresholds](crates/ferrodroid-daemon/src/overload.rs) for details.

An automatic pause requires the same ownership and process checks as a manual freeze. The guest stays paused until you act. Resuming clears the samples and gives the guest ten seconds before monitoring resumes. The kernel task and memory limits remain in effect. Check `metrics.protection` in `ferrodroid instance status guest-1` for the current reason. Older daemons omit this field and do not provide automatic protection.

</details>

<details>
<summary>How the daemon enforces limits and reports missing data</summary>

Each guest gets its own cgroup namespace. At startup the daemon checks that the kernel applied the task limit and any hard memory limit. A mismatch prevents startup. A CPU quota or soft memory limit mismatch produces a warning.

Run `ferrodroid instance status guest-1` with your guest ID and check `metrics.coverage`. If `cgroup_complete` is false, CPU accounting and limits may miss some processes. An asterisk marks a partial RAM reading. If these details are missing, check the installed daemon version. Rebuilding the project leaves an installed service unchanged.

Freezing a guest requires a complete membership check. If the launcher shows **Partial freeze**, choose **Resume** and review the warnings before continuing.

</details>

### Recovering after an engine restart

1. In **All instances**, select **Recovery** next to the affected guest. From the CLI, run `ferrodroid instance status guest-1` with your own guest ID and read the `recovery` field. The daemon blocks conflicting operations when it detects a guest from an earlier session.
2. Save progress in any responsive guest. Stop the guests the current engine still controls. Leave guest files, templates and ownership records intact.
3. When you can safely restart the host, reboot and check the guest status again. The default runtime directory is temporary. If recovery is still required, keep the data intact and report the redacted status and engine logs.

If the engine is offline, FerroDroid checks for ownership records, populated guest cgroups and mounted storage before changing a guest's storage or replacing a template. If a check fails or the engine gives an ambiguous answer, start the engine under the intended account and check the guest status before retrying. Keep the private lifecycle directory intact.

Guests started by older builds may have no ownership record. Check that all guests have stopped before upgrading the installed daemon.

## How it fits together

FerroDroid is written in Rust. The [launcher](crates/ferrodroid-ui) and [CLI](crates/ferrodroid-cli) run as your desktop user. The [Smithay compositor](crates/ferrodroid-compositor) receives guest surfaces over Wayland, imports DMA-BUFs and routes [input](crates/ferrodroid-input). The [image store](crates/ferrodroid-images) manages images, templates and writable layers.

The [daemon](crates/ferrodroid-daemon) handles mounts, namespaces, networking and container lifecycle. Clients use the [shared protocol](crates/ferrodroid-core) over `/run/ferrodroid/daemon.sock`. The socket uses mode `0600`. The daemon checks peer credentials and allows root and the configured desktop user.

## Optional systemd setup

By default, the launcher asks for PolicyKit authorization when you start the engine. With the optional [socket](contrib/ferrodroidd.socket) and [service](contrib/ferrodroidd.service), opening the launcher triggers a status check that starts the daemon. It stays available after you close the launcher. You still start Android guests manually.

> [!IMPORTANT]
> Root and **every process running under the selected desktop UID** get persistent access to the privileged engine. Choose a trusted account. Installation requires administrator authorization. Template capture still requires separate authorization.

<details>
<summary>Install, check, update or remove the systemd service</summary>

Build the release binaries first. Review [the installer](contrib/systemd.sh), then run these commands from the repository root as the desktop user who will control the engine. The first command checks the units without installing anything.

```fish
bash contrib/systemd.sh check
bash contrib/systemd.sh install
```

The installer records your desktop UID and data root and uses the default runtime directory. It installs the daemon at `/usr/local/libexec/ferrodroidd` and both units in `/etc/systemd/system`. Root owns all three files.

The installer enables the socket for future boots and starts it immediately unless a standalone daemon already owns it. In that case the existing session continues. Stop all guests normally before rebooting.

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

</details>

## Development

[Report a bug on GitHub](https://github.com/psquaredai/FerroDroid/issues). Include the commit, kernel, GPU, desktop session and Android image. Describe how to reproduce the problem, what you expected and what happened. Remove account IDs, tokens and personal paths from logs and screenshots. Keep guest data and templates private.

Before submitting changes, run the [workspace checks](ROADMAP.md#integration-checks). Keep custom `FERRODROID_DATA` and `FERRODROID_RUNTIME` directories outside the checkout. Review `git diff --cached` before committing.

## License

Copyright © 2026 FerroDroid Contributors.

You can redistribute and modify FerroDroid under the [GNU General Public License, version 3 only](LICENSE) (`GPL-3.0-only`). FerroDroid comes without any warranty, including the implied warranties of merchantability and fitness for a particular purpose.

Third-party dependencies retain their own licenses. Android images, Google apps, games and ARM translation binaries are obtained separately and remain subject to their own licenses.
