# Recovering from a disconnected Android display

A running Android guest mounts one Wayland socket. A new compositor listening at the same path creates a different socket. If the original process dies, stop the affected profiles, start a display, then relaunch the same profiles. Recreating player profiles or recapturing a template is unnecessary. Minimize the window to leave the game running. Closing a separate window stops its profile. Closing a shared display asks for confirmation before stopping the listed profiles. The display keeps serving Wayland clients until shutdown completes.

## What happened on the four-profile run

All four Android tombstones recorded a Wayland connection reset at 16:03:22.161 on December 14, 2026. The abort occurred in the Waydroid graphics composer. The original host display log ended just before that time. The logs do not establish why the host display exited.

The guest init rules restart SurfaceFlinger after the graphics composer exits. A SurfaceFlinger restart also restarts the running zygote, which in turn restarts media services. These rules are in the vendor graphics composer service definition, `surfaceflinger.rc` and `init.zygote64_32.rc` in the installed Android image.

The frozen process trees contained eight chains rooted at the audio service and mediaserver, one pair per profile. All eight roots had guest process IDs above 65,535. The 32-bit Bionic library in this image explicitly rejects IDs above that limit. The resulting `crash_dump32` processes recursively spawned more crash handlers. The four cgroups had zero OOM kills and zero task-limit rejections. The freezer contained the incident.

## Regression checks

- Close an idle display and verify it exits. Minimize an active display and verify Android stays up.
- Close a separate window while it is booting or running. Verify its socket survives until the engine confirms the stop and all surfaces disconnect.
- Cancel a shared display close. Verify all profiles stay up. Confirm on a second attempt and verify only that display’s profiles stop. Repeat in F9 single view.
- Check the guest PID range after a fresh start. On a kernel with a private PID limit and a higher host limit, `ferrodroid instance exec raid-1 -- cat /proc/sys/kernel/pid_max` should return 65536. Compare the host value before and after. On older kernels FerroDroid skips shared sysctls.
- Check that repeated samples of one SurfaceFlinger PID and missed samples cause no alerts. Four observed replacements in 30 seconds must trigger protection even at a normal task count.
- Launch the existing profiles and confirm stable game and SurfaceFlinger processes, no recurring crash handlers and no automatic pause. Use a disposable guest if testing an actual compositor failure.
