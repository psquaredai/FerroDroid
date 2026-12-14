# Game profiles

A **game profile** describes one Android package. A **player profile** is an Android instance with its own writable data. A template can contain several supported games. Each gets its own launch button. The launcher offers a suggested template name and default resource settings when it detects exactly one supported game.

## Game library

1. Start the engine and install a GApps image. Open **Game library** and select a game. **Google Play** opens the dedicated standalone instance `play-store`. Keep input sync off when signing in. The launcher does not request Google credentials. Google may ask you to sign in again.
2. Install or update the game in Android and leave the source running. If you already have the game in another standalone instance, start that instance instead. When multiple sources are available, select the one you want under **From**.
3. Choose **Import game**. FerroDroid asks Android for this package's paths and opens only the listed base and split APKs. The new `<game>-clean` template starts empty. Its only payload is the installer under `data-base/ferrodroid-apks`. No source account database, OBB, save, app data or Android settings are copied. The original source stays intact. A full capture with the same name blocks the import.
4. Choose **+ Create profiles**. Start with one player and use **Launch**. Android installs the game in this player's private storage. The game may require its own downloads, a login or a Play entitlement. Some games may not support installation this way. Keep your original until you verify access to any progress you want to keep.
5. Check stopped players or choose **All stopped** and click **Launch selected**. Each group of players belongs to one installation. **Open** starts the game inside an already running player. The library selection is independent of Quick launch groups.

## Update an installation

Install the update in the source through Google Play. Stop all players using that installation, including paused ones. Leave the source running. Select **Update game** in the library. FerroDroid checks the package, image and previous SHA-256 revision before publishing a replacement. A matching revision needs no update. The update replaces only the installer, leaving the writable player layers untouched.

The next launcher start of each affected player runs Android's package manager with replacement enabled. Each player records the revision only after a successful install. If installation fails, resolve the Android error and retry with **Open**. A raw CLI instance start only boots Android. Use the launcher to install or open the game.

## Full captures

Existing templates keep their players and appear under **Full capture**. No automatic migration occurs. **Templates → Capture template** copies a complete Android data partition, then removes known identity files by default. This can retain logins from other apps. The optional **Settings → Game profiles → Create source** workflow makes a standalone instance for this advanced mode. In a running standalone game, F6 offers a link to the APK-only import. F6 in `play-store` opens the library directly. FerroDroid rejects full captures and clones of `play-store`, including CLI captures with `--keep-accounts`.

The compatibility badge describes past testing of a game version. It cannot confirm account separation in a particular template. Hover over the game name on the template card for the known player ID location. `experimental` means unverified, `launch_tested` means a launch was observed, and `separate_ids` means distinct IDs were observed across fresh guests.

## Add a game

Add one TOML file under [game-profiles](../crates/ferrodroid-images/game-profiles/). Its filename without the extension is the profile ID. Use a short lowercase ID with dashes. Start conservatively, for example with `example.toml`.

```toml
name = "Example"
package = "com.example.game"
activity = "auto"
status = "experimental"
ram_mb = 4096
cpu_percent = 250
arm_bridge = "libhoudini.so"
shared = []
```

- Use an exact package name and a unique profile ID. Set `activity` to an Android activity class or `auto` to resolve the launcher activity. A configured class falls back to launcher resolution if it is unavailable.
- `player_id` is an optional description of where to check the ID. Never put real player IDs or credentials in a profile.
- Resource values are per instance. RAM is 2048–8192 MiB, CPU is 1–800 percent and the ARM bridge is `libhoudini.so` or `libndk_translation.so`.
- The following file rules apply to full captures only. APK-only imports never read the game's resource or private directories.
- Capture removes private package roots under `data`, `user/0`, `user_de/0` and `media/0/Android/media` relative to Android's data partition. Use `shared` for files to preserve under `media/0/Android/data/<package>`. With an empty list, that external directory is removed from the copy. APKs and OBBs stay. The CLI option `--keep-accounts` skips cleanup.
- Paths are package-relative and case-sensitive. A literal matches one component, `*` matches one component, `*.pck` matches a suffix, `{hash32}` matches 32 hexadecimal characters and `{version}` matches digits and dots. A final `/**` includes a complete resource tree. Absolute paths, traversal, unknown keys and shell commands are unsupported.
- The optional `private_external` list switches capture to removing **only** the listed external paths. This preserves the historical Epic Seven layout. Prefer the default allowlist for new games. In both modes, rebase refreshes only matching shared assets with actual replacements. `required_on_update` lists directories that must be nonempty before an update can replace the template.
- Templates store recognized packages. For older manifests, the launcher inspects installed APKs without rewriting the original. `ferrodroid template list` shows their profile IDs.

Run `cargo test --workspace` and `cargo build --release --workspace`. Cargo discovers TOML files at build time. Keep CLI, launcher and daemon builds in sync so privileged operations use the same bundled rules. Existing running processes keep their old rules until restarted. No Rust registration change is needed.
