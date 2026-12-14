use ferrodroid_core::{guard, wayland};

use anyhow::{Result, anyhow, bail};
use clap::{Parser, Subcommand, ValueEnum};
use ferrodroid_compositor::winit_host::{CompositorConfig, run_compositor_with_paths};
use ferrodroid_core::{
    CheckStatus, DaemonRequest, DaemonResponse, DevicePreset, DiagnosticReport, FerroPaths,
    InstanceState, LayoutMode,
};
use ferrodroid_images::{
    ImageChannel, ImageStore, InstanceStore, LINEAGE_20_SYSTEM_URL, LINEAGE_20_VENDOR_URL,
    TemplateStore, download_lineage_image, install_libhoudini_overlay, install_libndk_overlay,
};
use guard::RpcFailure;
use std::path::{Path, PathBuf};
use tracing_subscriber::EnvFilter;
use wayland::{DEFAULT_COMPOSITOR_SOCKET, DisplayTarget};

#[derive(Debug, Parser)]
#[command(
    name = "ferrodroid",
    version,
    about = "FerroDroid — Resource-efficient Rust multi-instance Android gaming emulator"
)]
struct Cli {
    /// Override data directory (defaults to $FERRODROID_DATA or ~/.local/share/ferrodroid).
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,

    /// Override runtime directory (defaults to /run/ferrodroid).
    #[arg(long, global = true)]
    runtime_dir: Option<PathBuf>,

    /// Override daemon Unix socket path.
    #[arg(long, global = true)]
    socket: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum LayoutArg {
    Grid,
    Single,
}

impl From<LayoutArg> for LayoutMode {
    fn from(value: LayoutArg) -> Self {
        match value {
            LayoutArg::Grid => LayoutMode::MultiGrid,
            LayoutArg::Single => LayoutMode::SingleWindows,
        }
    }
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Inspect Linux kernel, GPU, RAM, BinderFS, OverlayFS, and Wayland readiness.
    Doctor,
    /// Check connectivity to the privileged `ferrodroidd` daemon.
    Ping,
    /// Launch the unprivileged nested Smithay Wayland compositor (Zero-Copy DMA-BUF + Eco-Mode + Multi-Grid).
    Compositor {
        /// Wayland socket name inside $XDG_RUNTIME_DIR (clients connect via WAYLAND_DISPLAY=<name>).
        #[arg(long, default_value = DEFAULT_COMPOSITOR_SOCKET)]
        socket_name: String,
        /// Initial layout mode (switchable live anytime with F9).
        #[arg(long, value_enum, default_value_t = LayoutArg::Grid)]
        mode: LayoutArg,
        /// Target FPS for the focused instance.
        #[arg(long, default_value_t = 60)]
        fps: u32,
        /// Background FPS cap when Eco is enabled with F10. Eco starts off.
        #[arg(long, default_value_t = 10)]
        eco_fps: u32,
    },
    /// Manage Android base images (LineageOS 20 GAPPS x86_64).
    Image {
        #[command(subcommand)]
        action: ImageCommand,
    },
    /// Manage shared Read-Only `/data` Game-Templates (install a game once, share across 4+ instances).
    Template {
        #[command(subcommand)]
        action: TemplateCommand,
    },
    /// Create, clone, start, stop, freeze, and inspect Android instances.
    Instance {
        #[command(subcommand)]
        action: InstanceCommand,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ChannelArg {
    Gapps,
    Vanilla,
}

impl From<ChannelArg> for ImageChannel {
    fn from(value: ChannelArg) -> Self {
        match value {
            ChannelArg::Gapps => ImageChannel::Gapps,
            ChannelArg::Vanilla => ImageChannel::Vanilla,
        }
    }
}

#[derive(Debug, Subcommand)]
enum ImageCommand {
    /// List registered Android base images.
    List,
    /// Automatically download & register the latest LineageOS 20 (Android 13 x86_64) system + vendor image.
    Download {
        #[arg(long, default_value = "lineage-20-gapps-x86_64")]
        name: String,
        #[arg(long, value_enum, default_value_t = ChannelArg::Gapps)]
        channel: ChannelArg,
    },
    /// Download & install an Android 13 ARM64/ARM32 translation overlay (`houdini` or `ndk`).
    InstallArm64 {
        #[arg(long, default_value = "houdini")]
        engine: String,
    },
    /// Show official LineageOS 20 (Android 13 x86_64 GAPPS) image sources.
    Sources,
    /// Import local `system.img` and `vendor.img` files into the image store.
    Import {
        #[arg(long, default_value = "lineage-20-gapps-x86_64")]
        name: String,
        #[arg(long)]
        system: PathBuf,
        #[arg(long)]
        vendor: PathBuf,
        #[arg(long, default_value = "13")]
        android_version: String,
        #[arg(long, default_value_t = true)]
        gapps: bool,
        /// Symlink instead of copying multi-GB image files.
        #[arg(long, default_value_t = true)]
        symlink: bool,
    },
}

#[derive(Debug, Subcommand)]
enum TemplateCommand {
    /// List captured Read-Only Game-Templates.
    List,
    /// Capture a stopped setup instance's `/data` into a reusable Game-Template.
    Capture {
        /// Template name (e.g. "epic7-base").
        name: String,
        /// Source instance ID whose `/data` contains the installed & patched game.
        #[arg(long)]
        from: String,
        /// Optional description (e.g. "Epic Seven v1.x patched assets").
        #[arg(long, default_value = "")]
        description: String,
        /// Keep account data, including Epic Seven guest profiles and Android identifiers.
        #[arg(long, default_value_t = false)]
        keep_accounts: bool,
        /// Overwrite an existing template with the same name (e.g. after updating a game patch).
        #[arg(long, default_value_t = false)]
        overwrite: bool,
    },
    /// Publish the patched source and refresh one game's files in all dependent profiles.
    Update {
        name: String,
        /// Original standalone instance, stopped after patching without signing in.
        #[arg(long)]
        from: String,
        /// Android package ID, e.g. com.stove.epic7.google.
        #[arg(long)]
        package: String,
        /// Refuse if the full profile list differs from these IDs (repeat for each ID).
        #[arg(long = "expect-profile")]
        profiles: Vec<String>,
    },
    /// Delete a Game-Template.
    Delete { name: String },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum PresetArg {
    Rog8,
    S24u,
    Pixel8,
    Oneplus12,
}

impl From<PresetArg> for DevicePreset {
    fn from(value: PresetArg) -> Self {
        match value {
            PresetArg::Rog8 => DevicePreset::RogPhone8,
            PresetArg::S24u => DevicePreset::GalaxyS24Ultra,
            PresetArg::Pixel8 => DevicePreset::Pixel8Pro,
            PresetArg::Oneplus12 => DevicePreset::OnePlus12,
        }
    }
}

#[derive(Debug, Subcommand)]
enum InstanceCommand {
    /// Create one or more Android gaming instances (use `--template` + `--count 4` for multi-boxing).
    Create {
        name: String,
        #[arg(long, default_value = "lineage-20-gapps-x86_64")]
        image: String,
        /// Shared Read-Only `/data` Game-Template name (e.g. "epic7-base").
        #[arg(long)]
        template: Option<String>,
        /// Spawn N numbered instances at once (e.g. `--count 4` -> `<name>-1`..`<name>-4`).
        #[arg(long, default_value_t = 1)]
        count: u16,
        #[arg(long, value_enum, default_value_t = PresetArg::Rog8)]
        preset: PresetArg,
        #[arg(long, default_value_t = 1280)]
        width: u32,
        #[arg(long, default_value_t = 720)]
        height: u32,
        #[arg(long, default_value_t = 240)]
        dpi: u32,
        #[arg(long, default_value_t = 2048)]
        ram_high_mb: u64,
        #[arg(long, default_value_t = 3072)]
        ram_max_mb: u64,
        #[arg(long, default_value_t = 200)]
        cpu_percent: u32,
        #[arg(long, default_value_t = false)]
        low_ram: bool,
    },
    /// Clear stale shadowed APK/OBB/asset copies from an instance's `data-upper` after updating
    /// its Game-Template, while keeping account logins (`shared_prefs`/`databases`) intact.
    Rebase {
        id: String,
        /// Android package name(s) to rebase (e.g. `--package com.stove.epic7.google`).
        #[arg(long = "package", required = true)]
        packages: Vec<String>,
    },
    /// Copy an instance including game logins. Use create --template for separate guests.
    Clone { source: String, new_name: String },
    /// List configured instances and their identities/slots.
    List,
    /// Show detailed configuration for an instance.
    Show { id: String },
    /// Delete an instance's overlay delta and config.
    Delete { id: String },
    /// Start an instance via `ferrodroidd`, attached to the running FerroDroid compositor.
    Start {
        id: String,
        /// Socket name of the running `ferrodroid compositor` to attach to (inside $XDG_RUNTIME_DIR).
        #[arg(long, value_name = "SOCKET_NAME", default_value = DEFAULT_COMPOSITOR_SOCKET)]
        compositor: String,
        /// Attach to this Wayland socket instead (absolute path, or a name inside $XDG_RUNTIME_DIR).
        #[arg(long, conflicts_with_all = ["compositor", "headless"])]
        wayland_socket: Option<String>,
        /// Start without any display attachment.
        #[arg(long, conflicts_with = "compositor")]
        headless: bool,
    },
    /// Stop a running instance via `ferrodroidd`.
    Stop {
        id: String,
        #[arg(long, default_value_t = false)]
        force: bool,
    },
    /// Instant 0% CPU freeze via cgroups v2 freezer.
    Freeze { id: String },
    /// Resume a frozen instance.
    Thaw { id: String },
    /// Show live status, RAM/CPU telemetry and any recovery instructions.
    Status { id: String },
    /// Execute a command inside a running Android container (e.g. `ferrodroid instance exec e7-master -- logcat -d`).
    Exec {
        id: String,
        #[arg(last = true, required = true)]
        cmd: Vec<String>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let default_paths = FerroPaths::discover();
    let paths = FerroPaths::from_root(
        cli.data_dir.unwrap_or(default_paths.data_root),
        cli.runtime_dir.unwrap_or(default_paths.runtime_dir),
    );
    let socket = cli.socket.unwrap_or_else(|| paths.daemon_socket());

    match cli.command {
        Command::Doctor => run_doctor(&paths),
        Command::Ping => {
            let resp = send_rpc(&socket, DaemonRequest::Ping, "ping").await?;
            print_expected(resp, "ping", |r| matches!(r, DaemonResponse::Pong { .. }))
        }
        Command::Compositor {
            socket_name,
            mode,
            fps,
            eco_fps,
        } => {
            tracing_subscriber::fmt()
                .with_env_filter(
                    EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
                )
                .init();
            run_compositor_with_paths(
                CompositorConfig {
                    socket_name,
                    initial_mode: mode.into(),
                    focused_fps: fps,
                    eco_background_fps: eco_fps,
                },
                socket,
                paths,
            )
        }
        Command::Image { action } => handle_image(action, &paths),
        Command::Template { action } => handle_template(action, &paths, &socket),
        Command::Instance { action } => handle_instance(action, &paths, &socket).await,
    }
}

fn run_doctor(paths: &FerroPaths) -> Result<()> {
    let report = DiagnosticReport::collect();
    println!("FerroDroid Host Diagnostics");
    println!("===========================");
    println!("Kernel:      {}", report.kernel_release);
    println!("CPU Threads: {}", report.cpu_threads);
    println!(
        "RAM:         {} MiB available / {} MiB total",
        report.available_ram_mb, report.total_ram_mb
    );
    println!("Data Root:   {}", paths.data_root.display());
    println!("Daemon Sock: {}", paths.daemon_socket().display());
    println!();

    for check in &report.checks {
        let icon = match check.status {
            CheckStatus::Pass => "[PASS]",
            CheckStatus::Warn => "[WARN]",
            CheckStatus::Fail => "[FAIL]",
        };
        println!("{icon} {:<48} {}", check.name, check.detail);
    }

    println!();
    if report.is_ready_for_containers() {
        let est_instances = (report.available_ram_mb / 512).max(1);
        println!(
            "Result: READY for Linux Container Backend (estimated ~{est_instances}+ simultaneous lightweight instances on current free RAM)."
        );
    } else {
        println!("Result: MISSING REQUIRED KERNEL/GPU FEATURES (see [FAIL] items above).");
    }

    let images = ImageStore::new(paths.clone())
        .list_images()
        .unwrap_or_default();
    println!("Registered Base Images: {}", images.len());
    for img in images {
        println!(
            "  - {} (Android {}, {}, GAPPS={})",
            img.name, img.android_version, img.arch, img.has_gapps
        );
    }
    let has_libndk = paths
        .overlays_dir()
        .join("libndk_translation/system")
        .exists();
    println!(
        "ARM64 Translation (libndk): {}",
        if has_libndk {
            "installed"
        } else {
            "not installed (run `ferrodroid image install-arm64`)"
        }
    );
    Ok(())
}

fn handle_image(action: ImageCommand, paths: &FerroPaths) -> Result<()> {
    paths.ensure_base_dirs()?;
    let store = ImageStore::new(paths.clone());

    match action {
        ImageCommand::List => {
            let images = store.list_images()?;
            if images.is_empty() {
                println!("No base images registered yet.");
                println!("Run `ferrodroid image sources` for LineageOS 20 GAPPS download links.");
                return Ok(());
            }
            for img in images {
                println!(
                    "{:<28} Android {:<4} {:<8} gapps={}  system={}",
                    img.name,
                    img.android_version,
                    img.arch,
                    img.has_gapps,
                    img.system_img.display()
                );
            }
            Ok(())
        }
        ImageCommand::Download { name, channel } => {
            let manifest = download_lineage_image(paths, &name, channel.into())?;
            println!(
                "Downloaded and registered `{}` (Android {}, GAPPS={}, system={})",
                manifest.name,
                manifest.android_version,
                manifest.has_gapps,
                manifest.system_img.display()
            );
            Ok(())
        }
        ImageCommand::InstallArm64 { engine } => {
            let (label, overlay) = match engine.to_lowercase().as_str() {
                "houdini" | "libhoudini" => ("libhoudini", install_libhoudini_overlay(paths)?),
                "ndk" | "libndk" | "libndk_translation" => {
                    ("libndk_translation", install_libndk_overlay(paths)?)
                }
                other => anyhow::bail!(
                    "unknown ARM64 engine `{other}` — supported values: `houdini`, `ndk`"
                ),
            };
            println!(
                "Installed Android 13 {label} (ARM64/ARM32) overlay at {}",
                overlay.display()
            );
            Ok(())
        }
        ImageCommand::Sources => {
            println!("Recommended Android 13 x86_64 GAPPS Base Images (Waydroid/LineageOS 20):");
            println!("  System: {LINEAGE_20_SYSTEM_URL}");
            println!("          -> download `lineage-20.0-*-GAPPS-waydroid_x86_64-system.zip`");
            println!("  Vendor: {LINEAGE_20_VENDOR_URL}");
            println!("          -> download `lineage-20.0-*-MAINLINE-waydroid_x86_64-vendor.zip`");
            println!();
            println!("After unzipping `system.img` and `vendor.img`, register them with:");
            println!(
                "  ferrodroid image import --system /path/to/system.img --vendor /path/to/vendor.img"
            );
            Ok(())
        }
        ImageCommand::Import {
            name,
            system,
            vendor,
            android_version,
            gapps,
            symlink,
        } => {
            let manifest = store.import_local_image(
                &name,
                &system,
                &vendor,
                &android_version,
                gapps,
                symlink,
            )?;
            println!(
                "Registered image `{}` (Android {}, system={}, vendor={})",
                manifest.name,
                manifest.android_version,
                manifest.system_img.display(),
                manifest.vendor_img.display()
            );
            Ok(())
        }
    }
}

fn handle_template(action: TemplateCommand, paths: &FerroPaths, socket: &Path) -> Result<()> {
    paths.ensure_base_dirs()?;
    let templates = TemplateStore::new(paths.clone());
    let instances = InstanceStore::new(paths.clone());

    match action {
        TemplateCommand::List => {
            let items = templates.list()?;
            if items.is_empty() {
                println!("No Game-Templates captured yet.");
                println!(
                    "Workflow: install & patch a game in a setup instance, stop it, then run:"
                );
                println!("  ferrodroid template capture epic7-base --from setup-inst");
                return Ok(());
            }
            println!(
                "{:<20} {:<18} {:<10} {:<20} DESCRIPTION",
                "TEMPLATE", "SOURCE", "SANITIZED", "GAME PROFILES"
            );
            for tpl in items {
                println!(
                    "{:<20} {:<18} {:<10} {:<20} {}",
                    tpl.name,
                    tpl.source_instance,
                    tpl.sanitized_identity,
                    tpl.games()
                        .map(|g| g.id.as_str())
                        .collect::<Vec<_>>()
                        .join(", "),
                    tpl.description
                );
            }
            Ok(())
        }
        TemplateCommand::Capture {
            name,
            from,
            description,
            keep_accounts,
            overwrite,
        } => {
            let src_cfg = instances.load(&from)?;
            guard::guard_capture(paths, socket, &src_cfg, &name, overwrite)?;
            let manifest = templates.capture_from_instance(
                &name,
                &src_cfg.id,
                &src_cfg.image_name,
                &description,
                !keep_accounts,
                overwrite,
            )?;
            println!(
                "Captured Game-Template `{}` from `{}` (sanitized_identity={}, data_base={})",
                manifest.name,
                manifest.source_instance,
                manifest.sanitized_identity,
                manifest.data_base.display()
            );
            println!(
                "Create 4 shared-data instances now with:\n  ferrodroid instance create game --template {} --count 4",
                manifest.name
            );
            Ok(())
        }
        TemplateCommand::Update {
            name,
            from,
            package,
            profiles,
        } => {
            let count = templates.update_game(socket, &name, &from, &package, &profiles)?;
            println!(
                "Updated `{name}` from `{from}` and refreshed {count} profile(s) for `{package}`."
            );
            Ok(())
        }
        TemplateCommand::Delete { name } => {
            guard::guard_template_delete_with(&guard::HostRoots::system(), paths, socket, &name)?;
            templates.delete(&name)?;
            println!("Deleted Game-Template `{name}`");
            Ok(())
        }
    }
}

async fn handle_instance(action: InstanceCommand, paths: &FerroPaths, socket: &Path) -> Result<()> {
    paths.ensure_base_dirs()?;
    let store = InstanceStore::new(paths.clone());
    let templates = TemplateStore::new(paths.clone());

    match action {
        InstanceCommand::Create {
            name,
            image,
            template,
            count,
            preset,
            width,
            height,
            dpi,
            ram_high_mb,
            ram_max_mb,
            cpu_percent,
            low_ram,
        } => {
            let template = template
                .map(|tpl| templates.get(&tpl).map(|manifest| manifest.name))
                .transpose()?;
            let total = count.max(1);
            let mut created: Vec<String> = Vec::new();
            for i in 1..=total {
                let inst_name = if total == 1 {
                    name.clone()
                } else {
                    format!("{name}-{i}")
                };
                let result = store.create_configured(&inst_name, &image, preset.into(), |cfg| {
                    cfg.data_template = template.clone();
                    cfg.display.width = width;
                    cfg.display.height = height;
                    cfg.display.dpi = dpi;
                    cfg.resources.memory_high_mb = ram_high_mb;
                    cfg.resources.memory_max_mb = ram_max_mb;
                    cfg.resources.cpu_quota_percent = cpu_percent;
                    cfg.resources.low_ram_mode = low_ram;
                });
                let cfg = match result {
                    Ok(cfg) => cfg,
                    Err(err) => bail!(
                        "{}creating `{inst_name}` failed: {err:#}",
                        partial_prefix(&created, total)
                    ),
                };
                created.push(cfg.id.clone());

                println!(
                    "Created instance `{}` (id={}, template={}, model={}, IP={}, ADB={}, {}x{}@{}dpi)",
                    cfg.name,
                    cfg.id,
                    cfg.data_template.as_deref().unwrap_or("standalone"),
                    cfg.device.model,
                    cfg.network.ip_address(),
                    cfg.network.adb_port(),
                    cfg.display.width,
                    cfg.display.height,
                    cfg.display.dpi
                );
            }
            Ok(())
        }
        InstanceCommand::Rebase { id, packages } => {
            let cfg = store.load(&id)?;
            if cfg.data_template.is_none() {
                bail!(
                    "instance `{}` does not use a Game-Template, so there is nothing to rebase",
                    cfg.id
                );
            }
            guard::guard_instance_op(paths, socket, &cfg.id, &format!("rebase `{}`", cfg.id))?;
            let summary = templates.rebase_instance(&cfg.id, &packages)?;
            println!(
                "Rebased `{id}`: removed {} shadowed path(s), reclaimed {} KiB (account logins preserved).",
                summary.removed_paths.len(),
                summary.reclaimed_bytes / 1024
            );
            Ok(())
        }
        InstanceCommand::Clone { source, new_name } => {
            let src_cfg = store.load(&source)?;
            guard::guard_instance_op(
                paths,
                socket,
                &src_cfg.id,
                &format!("clone `{}`", src_cfg.id),
            )?;
            let cloned = store.clone_instance(&src_cfg.id, &new_name)?;
            println!(
                "Cloned `{source}` -> `{}` (id={}, new serial={}, IP={}, ADB={})",
                cloned.name,
                cloned.id,
                cloned.device.serial,
                cloned.network.ip_address(),
                cloned.network.adb_port()
            );
            Ok(())
        }
        InstanceCommand::List => {
            let items = store.list()?;
            if items.is_empty() {
                println!("No instances created yet. Try: ferrodroid instance create game-1");
                return Ok(());
            }
            println!(
                "{:<16} {:<16} {:<16} {:<12} {:<13} {:<6} {:<10}",
                "ID", "TEMPLATE", "MODEL", "RESOLUTION", "IP", "ADB", "ECO FPS"
            );
            for cfg in items {
                println!(
                    "{:<16} {:<16} {:<16} {:<12} {:<13} {:<6} {}",
                    cfg.id,
                    cfg.data_template.as_deref().unwrap_or("-"),
                    cfg.device.model,
                    format!("{}x{}", cfg.display.width, cfg.display.height),
                    cfg.network.ip_address(),
                    cfg.network.adb_port(),
                    if cfg.eco_mode.enabled {
                        format!("{} fps", cfg.eco_mode.background_fps)
                    } else {
                        "off".into()
                    }
                );
            }
            Ok(())
        }
        InstanceCommand::Show { id } => {
            let cfg = store.load(&id)?;
            println!("{}", toml::to_string_pretty(&cfg)?);
            Ok(())
        }
        InstanceCommand::Delete { id } => {
            guard::guard_instance_op(paths, socket, &id, &format!("delete instance `{id}`"))?;
            store.delete(&id)?;
            println!("Deleted instance `{id}`");
            Ok(())
        }
        InstanceCommand::Start {
            id,
            compositor,
            wayland_socket,
            headless,
        } => {
            let cfg = store.load(&id)?;
            let target = match (&wayland_socket, headless) {
                (_, true) => DisplayTarget::Headless,
                (Some(explicit), false) => DisplayTarget::Explicit(explicit),
                (None, false) => DisplayTarget::Compositor(&compositor),
            };
            let runtime = wayland::runtime_dir_from_env();
            // The compositor takes an exclusive lease before closing. Multiple
            // CLI starts may still share a grid while it is open.
            let _launch_lock = if let DisplayTarget::Compositor(name) = target {
                let path = wayland::socket_path(runtime.as_deref(), name)?;
                let file = wayland::display_lock_file(&path)?;
                file.try_lock_shared()
                    .map_err(|e| anyhow!("Display is busy or closing: {e}"))?;
                Some(file)
            } else {
                None
            };
            let display = wayland::resolve_display(target, runtime.as_deref())?;
            match &display {
                Some(sock) => println!(
                    "Attaching `{}` to Wayland socket {}",
                    cfg.id,
                    sock.display()
                ),
                None => println!("Starting `{}` headless (no display attachment)", cfg.id),
            }
            let what = format!("start `{}`", cfg.id);
            let resp = send_rpc(
                socket,
                DaemonRequest::StartInstance {
                    config: cfg,
                    wayland_socket: display.map(|p| p.to_string_lossy().into_owned()),
                },
                &what,
            )
            .await?;
            if let DaemonResponse::InstanceStatus { instance } = &resp
                && matches!(
                    instance.state,
                    InstanceState::Failed | InstanceState::Stopped | InstanceState::Stopping
                )
            {
                bail!(
                    "ferrodroidd reported `{}` as {:?} after the start request",
                    instance.id,
                    instance.state
                );
            }
            print_expected(resp, &what, |r| {
                matches!(r, DaemonResponse::InstanceStatus { .. })
            })
        }
        InstanceCommand::Stop { id, force } => {
            let what = format!("stop `{id}`");
            let resp = send_rpc(
                socket,
                DaemonRequest::StopInstance {
                    instance_id: id,
                    force,
                },
                &what,
            )
            .await?;
            print_expected(resp, &what, |r| matches!(r, DaemonResponse::Ok { .. }))
        }
        InstanceCommand::Freeze { id } => {
            let what = format!("freeze `{id}`");
            let resp = send_rpc(
                socket,
                DaemonRequest::FreezeInstance { instance_id: id },
                &what,
            )
            .await?;
            print_expected(resp, &what, |r| matches!(r, DaemonResponse::Ok { .. }))
        }
        InstanceCommand::Thaw { id } => {
            let what = format!("thaw `{id}`");
            let resp = send_rpc(
                socket,
                DaemonRequest::ThawInstance { instance_id: id },
                &what,
            )
            .await?;
            print_expected(resp, &what, |r| matches!(r, DaemonResponse::Ok { .. }))
        }
        InstanceCommand::Status { id } => {
            let what = format!("query the status of `{id}`");
            let resp =
                send_rpc(socket, DaemonRequest::GetStatus { instance_id: id }, &what).await?;
            print_expected(resp, &what, |r| {
                matches!(r, DaemonResponse::InstanceStatus { .. })
            })
        }
        InstanceCommand::Exec { id, cmd } => {
            let what = format!("run a command in `{id}`");
            let resp = send_rpc(
                socket,
                DaemonRequest::Exec {
                    instance_id: id,
                    args: cmd,
                },
                &what,
            )
            .await?;
            match resp {
                DaemonResponse::ExecOutput {
                    exit_code,
                    stdout,
                    stderr,
                } => {
                    if !stdout.is_empty() {
                        print!("{stdout}");
                    }
                    if !stderr.is_empty() {
                        eprint!("{stderr}");
                    }
                    if exit_code != 0 {
                        bail!("command exited with status {exit_code}");
                    }
                    Ok(())
                }
                other => print_expected(other, &what, |_| false),
            }
        }
    }
}

/// Sends one request to `ferrodroidd` and distinguishes an offline daemon from a request
/// whose outcome is unknown.
async fn send_rpc(socket: &Path, req: DaemonRequest, what: &str) -> Result<DaemonResponse> {
    let socket_path = socket.to_path_buf();
    let result =
        tokio::task::spawn_blocking(move || guard::rpc_call(&socket_path, &req, None)).await?;
    result.map_err(|failure| rpc_failure_error(&failure, socket, what))
}

fn rpc_failure_error(failure: &RpcFailure, socket: &Path, what: &str) -> anyhow::Error {
    match failure {
        RpcFailure::Offline(reason) => anyhow!(
            "cannot {what}: ferrodroidd is not running ({reason}). Start it with \
             `sudo ferrodroidd` or the ferrodroidd service (socket {}).",
            socket.display()
        ),
        RpcFailure::NotDelivered(reason) => {
            anyhow!("cannot {what}: the request did not reach ferrodroidd ({reason})")
        }
        RpcFailure::Unconfirmed(reason) => anyhow!(
            "{what}: the request was sent, but ferrodroidd did not confirm it ({reason}). \
             The outcome is unknown; check with `ferrodroid instance status <id>`."
        ),
    }
}

/// Prints `resp` if it is the answer `expected` accepts; daemon errors and unexpected
/// answers become failures so they are never reported as success.
fn print_expected(
    resp: DaemonResponse,
    what: &str,
    expected: impl Fn(&DaemonResponse) -> bool,
) -> Result<()> {
    check_expected(&resp, what, expected)?;
    println!("{}", serde_json::to_string_pretty(&resp)?);
    Ok(())
}

fn check_expected(
    resp: &DaemonResponse,
    what: &str,
    expected: impl Fn(&DaemonResponse) -> bool,
) -> Result<()> {
    match resp {
        DaemonResponse::Error { message } => bail!("cannot {what}: daemon error: {message}"),
        other if expected(other) => Ok(()),
        other => bail!(
            "{what}: ferrodroidd sent an unexpected `{}` answer; the outcome is unknown",
            guard::response_kind(other)
        ),
    }
}

fn partial_prefix(created: &[String], total: u16) -> String {
    if created.is_empty() {
        String::new()
    } else {
        format!(
            "created {} of {total} instance(s) ({}) before an error; ",
            created.len(),
            created.join(", ")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn parse(args: &[&str]) -> std::result::Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("ferrodroid").chain(args.iter().copied()))
    }

    fn start_args(cli: Cli) -> (String, Option<String>, bool) {
        match cli.command {
            Command::Instance {
                action:
                    InstanceCommand::Start {
                        compositor,
                        wayland_socket,
                        headless,
                        ..
                    },
            } => (compositor, wayland_socket, headless),
            other => panic!("unexpected command {other:?}"),
        }
    }

    #[test]
    fn cli_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn start_defaults_to_the_default_compositor() {
        let (compositor, explicit, headless) =
            start_args(parse(&["instance", "start", "a"]).unwrap());
        assert_eq!(compositor, DEFAULT_COMPOSITOR_SOCKET);
        assert_eq!(explicit, None);
        assert!(!headless);
    }

    #[test]
    fn start_accepts_headless_and_explicit_sockets() {
        let (_, _, headless) =
            start_args(parse(&["instance", "start", "a", "--headless"]).unwrap());
        assert!(headless);
        let (_, explicit, _) = start_args(
            parse(&[
                "instance",
                "start",
                "a",
                "--wayland-socket",
                "/run/user/1/wl",
            ])
            .unwrap(),
        );
        assert_eq!(explicit.as_deref(), Some("/run/user/1/wl"));
        let (compositor, _, _) =
            start_args(parse(&["instance", "start", "a", "--compositor", "ferrodroid-1"]).unwrap());
        assert_eq!(compositor, "ferrodroid-1");
    }

    #[test]
    fn start_rejects_conflicting_display_choices() {
        assert!(
            parse(&[
                "instance",
                "start",
                "a",
                "--headless",
                "--wayland-socket",
                "x"
            ])
            .is_err()
        );
        assert!(parse(&["instance", "start", "a", "--headless", "--compositor", "x"]).is_err());
        assert!(
            parse(&[
                "instance",
                "start",
                "a",
                "--compositor",
                "x",
                "--wayland-socket",
                "y"
            ])
            .is_err()
        );
    }

    #[test]
    fn unexpected_or_error_answers_are_not_success() {
        let ok = DaemonResponse::Ok {
            message: "done".into(),
        };
        assert!(
            check_expected(&ok, "stop `a`", |r| matches!(r, DaemonResponse::Ok { .. })).is_ok()
        );
        let err = check_expected(&ok, "start `a`", |r| {
            matches!(r, DaemonResponse::InstanceStatus { .. })
        })
        .unwrap_err();
        assert!(err.to_string().contains("unexpected `ok`"), "{err}");
        let daemon_err = DaemonResponse::Error {
            message: "busy".into(),
        };
        let err = check_expected(&daemon_err, "stop `a`", |_| true).unwrap_err();
        assert!(err.to_string().contains("daemon error: busy"), "{err}");
    }

    #[test]
    fn rpc_failures_explain_the_outcome() {
        let sock = Path::new("/run/ferrodroid/daemon.sock");
        let offline = rpc_failure_error(&RpcFailure::Offline("gone".into()), sock, "stop `a`");
        assert!(offline.to_string().contains("not running"));
        let unknown = rpc_failure_error(
            &RpcFailure::Unconfirmed("timeout".into()),
            sock,
            "start `a`",
        );
        assert!(unknown.to_string().contains("outcome is unknown"));
    }

    #[test]
    fn partial_batches_report_confirmed_instances_only() {
        assert_eq!(partial_prefix(&[], 4), "");
        let msg = partial_prefix(&["g-1".into(), "g-2".into()], 4);
        assert!(msg.contains("2 of 4") && msg.contains("g-1, g-2"), "{msg}");
    }
}
