# Epic Seven guest isolation and Eco retest · 2026-12-12

Four fresh guests shared one patched Epic Seven installation. The operator signed in as a guest in each tile. All four reached the Captain Krau dialogue and stayed there through both comparisons. There was no visible disconnect. After restarting Android, the four title screens showed four distinct player identifiers. The [earlier run](2026-12-12-epic7.md) had shown one repeated player identity and disconnects after sign-in. These are client observations. Server logs were unavailable. This report omits account identifiers.

## Results at the tutorial dialogue

The focused tile continued presenting 60 FPS. With Eco enabled, the others presented 10 FPS each. With four guests, test CPU time fell by about 51% and graphics engine time by about 58% in the main comparison. A second pair in reverse order also showed lower CPU and graphics time. PSS fell over time in both modes. This test does not establish a RAM saving. VRAM stayed similar.

| Guests | Eco | Seconds | PSS (GiB) | CPU | GPU time | VRAM estimate (MiB) | FPS first | FPS others |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | Off | 40 | 2.38 | 1.43% | 1.80% | 537–664 | 60.0 | — |
| 1 | On | 40 | 2.39 | 1.37% | 1.81% | 537–664 | 60.0 | — |
| 2 | Off | 40 | 4.24 | 2.63% | 2.96% | 1084–1261 | 60.0 | 60.0 |
| 2 | On | 40 | 4.19 | 2.27% | 1.91% | 1082–1258 | 60.0 | 10.0 |
| 4 | Off | 40 | 10.95 | 6.67% | 6.42% | 2028–2450 | 60.0 | 60.0 |
| 4 | On | 40 | 10.31 | 3.25% | 2.70% | 2023–2444 | 60.0 | 10.0 |
| 4 | Off | 20 | 8.67 | 6.26% | 6.13% | 2028–2450 | 60.0 | 60.0 |
| 4 | On | 20 | 9.02 | 2.84% | 2.71% | 2023–2445 | 60.0 | 10.0 |

The dialogue was waiting for input. These figures describe a short session at that prompt. Longer fights, actual audio playback and other Android builds need separate testing. The [CSV](2026-12-12-epic7-retest.csv) contains the group metrics and individual game layer rates.

## One installation, separate profiles

The eight-window check used the standard release binaries from `564ef01`. Four guests retained their separate sign-ins, and four new guests stayed at the login screen. With Eco enabled, the active game layer presented about 60 FPS and all seven others about 10 FPS. The four additional guests used the default CLI bridge settings. The daemon selected libhoudini to match the installed overlay.

After a clean shutdown the eight guests and their shared layers occupied **16.15 GiB**.

| Component | Allocated KiB | GiB |
| --- | ---: | ---: |
| Android image | 3,071,212 | 2.93 |
| libhoudini | 212,780 | 0.20 |
| Shared game template | 10,008,576 | 9.54 |
| Four guests after sign-in | 1,936,872 | 1.85 |
| Four additional guests at login | 1,700,712 | 1.62 |
| Total | 16,930,152 | 16.15 |

Totals use the original KiB measurements before rounding.

The game's `files/gameres` directory accounts for 8.52 GiB **within** the template. The four guests at the end of the tutorial comparison used 472 MiB each, including about 46 MiB each in the game's external data folder. Eight at that size would use about 16.4 GiB including the shared layers. This is a projection for newly created guests. It excludes the separate setup master, other installed images, build products, backups and later per-profile patches.

The storage tally sums `du -skx` on each instance directory with merged mounts excluded, plus the single game base, Android image directory and ARM overlay. This estimates allocated blocks and may double-count reflinked extents. It is not a measurement of unique physical SSD blocks.

## Intro playback

With no host PulseAudio socket in the isolated test directory, the Waydroid audio driver repeatedly failed to open PCM output after 100 attempts. All four intro videos barely advanced even while Android presented the same pictures at 60 FPS. Switching just the first guest to the default silent audio driver advanced its video while the other three stayed behind. The remaining three caught up to normal playback speed after the same change. The generic audio property alone still loaded the Waydroid driver on this image. The daemon now also sets the primary audio module at startup when the host socket is absent. On cold boot all eight guests loaded `audio.primary.default.so` without manual intervention. AudioFlinger advanced at about 48,000 frames per second in each guest. Desktop audio with a working socket was outside this test.

## Method and limits

- CachyOS 7.3.8-1-cachyos, KDE Wayland, Ryzen 7 9800X3D, 16 logical CPUs, Radeon RX 9070 XT. LineageOS 20 GApps x86_64, Android 13, libhoudini, Epic Seven 1.0.1055, 1280 × 720 at 160 dpi per guest. Networking was isolated with user-mode outbound connectivity. No host audio or desktop launcher.
- For the timed runs a development build compiled in release mode from `68a1c25` with the pacing and isolation changes used a temporary control socket to set focus and the same Eco flag as F10. A worker matched Wayland client processes to Android guests and requested a per-UID frame rate using [Android 13 SurfaceFlinger](https://android.googlesource.com/platform/frameworks/native/+/refs/heads/android13-release/services/surfaceflinger/SurfaceFlinger.cpp#6072). The command is version specific. Other releases retain callback pacing only. A forced compositor exit may leave an override until the guest restarts.
- Four guests ran off/on, followed by a shorter on/off check. Two ran on/off and one ran off/on. Extra guests stopped between stages. Tile one stayed focused. Sampling started after four seconds, or 15 seconds for multi-guest Eco to refresh the presentation history. Each window checked the overrides, guest count, Eco state, focus and Epic Seven layer timestamps. The frame rate is a presentation rate measured from SurfaceFlinger BLAST timestamps every five seconds. Repeated images count as presentations. The background column averages all other guests.
- PSS combines guest PID namespace samples with daemon and compositor PSS. CPU is the fraction of total machine capacity used by the parent test cgroup minus its sampler, plus the compositor. The external networking helper is excluded. Guest and daemon counters were collected at 1 Hz and compositor counters at 2 Hz.
- GPU time sums changes in `drm-engine-gfx` per distinct DRM client divided by wall time. Work can overlap. Whole-card load in the CSV includes unrelated desktop activity. The VRAM estimates exclude and include shared buffers respectively. Shared allocations may be counted multiple times.
