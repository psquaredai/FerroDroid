//! Keep the Play account in one standalone guest. Only transfer the base APK
//! and its installed splits into an entirely new Android data directory.
use super::*;
use anyhow::{bail, ensure};
use rustix::fs::{Mode, OFlags, ResolveFlags, openat2};
use std::fs::File;

pub use ferrodroid_images::PLAY_STORE as STORE;

#[derive(Clone, Debug)]
pub enum Setup {
    Store,
    Source,
    Import {
        source: String,
        revision: Option<String>,
    },
}

fn apk_paths<'a>(output: &'a str, package: &str) -> Result<Vec<&'a str>> {
    let mut apks = Vec::new();
    let mut base = false;
    let mut parent = None;
    for line in output.lines() {
        let path = line
            .strip_prefix("package:/data/app/")
            .context("Unexpected APK path")?;
        let (dir, name) = path.rsplit_once('/').context("Missing APK directory")?;
        let pkg = match dir.split_once('/') {
            Some((wrapper, leaf)) if wrapper.starts_with("~~") && !leaf.contains('/') => leaf,
            None => dir,
            _ => bail!("Unexpected APK directory"),
        };
        ensure!(
            pkg == package
                || pkg
                    .strip_prefix(package)
                    .is_some_and(|s| s.starts_with('-')),
            "Android reported a different package"
        );
        ensure!(
            parent.replace(dir).is_none_or(|p| p == dir),
            "Mixed APK directories"
        );
        ensure!(
            path.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"/~._-+=".contains(&c)),
            "Invalid APK path"
        );
        if name == "base.apk" {
            ensure!(!base, "Duplicate base APK");
            base = true;
        } else {
            ensure!(
                name.starts_with("split_") && name.ends_with(".apk"),
                "Unexpected APK file"
            );
        }
        ensure!(!apks.contains(&path), "Duplicate APK");
        apks.push(path);
    }
    ensure!(base, "Finish installing the game in Google Play first");
    apks.sort_unstable();
    Ok(apks)
}

fn installed_apks(paths: &FerroPaths, source: &str, game: &GameProfile) -> Result<Vec<File>> {
    let output = send_daemon_request(
        &paths.daemon_socket(),
        &DaemonRequest::Exec {
            instance_id: source.into(),
            args: ["pm", "path", "--user", "0", &game.package]
                .map(String::from)
                .into(),
        },
    )?;
    let DaemonResponse::ExecOutput {
        exit_code: 0,
        stdout,
        ..
    } = output
    else {
        bail!("Start {source} and finish installing {} first.", game.name);
    };
    let root = File::open(paths.instances_dir())?;
    apk_paths(&stdout, &game.package)?
        .into_iter()
        .map(|rel| {
            let path = Path::new(source).join("data/app").join(rel);
            let apk = File::from(openat2(
                &root,
                &path,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
                Mode::empty(),
                ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
            )?);
            ensure!(apk.metadata()?.is_file(), "Invalid APK");
            Ok(apk)
        })
        .collect()
}

fn boot(
    paths: &FerroPaths,
    cs: &CompositorSettings,
    config: InstanceConfig,
) -> Result<Option<u32>> {
    let (display, _launch_lock) = ensure_instance_display(cs, &config.id)?;
    let id = config.id.clone();
    let req = DaemonRequest::StartInstance {
        config,
        wayland_socket: Some(display.to_string_lossy().into_owned()),
    };
    match guard::rpc_call(&paths.daemon_socket(), &req, Some(START_TIMEOUT))? {
        DaemonResponse::InstanceStatus { instance }
            if instance.id == id && instance.state == InstanceState::Running =>
        {
            Ok(instance.metrics.pid)
        }
        DaemonResponse::Error { message } => bail!("{message}"),
        _ => bail!("Check the status of {id} before retrying"),
    }
}

pub(super) fn run(
    paths: &FerroPaths,
    cs: &CompositorSettings,
    game: &GameProfile,
    action: Setup,
) -> Result<String> {
    let store = InstanceStore::new(paths.clone());
    let socket = paths.daemon_socket();
    if let Setup::Import { source, revision } = action {
        let config = store.load(&source)?;
        ensure!(
            config.data_template.is_none(),
            "Choose a standalone installation"
        );
        let apks = installed_apks(paths, &config.id, game)?;
        let changed = TemplateStore::new(paths.clone()).publish_installation(
            game,
            &config,
            apks,
            revision.as_deref(),
        )?;
        return Ok(match (changed, revision) {
            (false, _) => format!("{} is already up to date.", game.name),
            (_, Some(_)) => format!(
                "{} will update on the next launch of each profile.",
                game.name
            ),
            _ => format!(
                "{} is ready. Create a player profile in Game library.",
                game.name
            ),
        });
    }
    let config = match store.list()?.into_iter().find(|cfg| cfg.id == STORE) {
        Some(config) => config,
        None if matches!(action, Setup::Store) => {
            let image = ImageStore::new(paths.clone())
                .list_images()?
                .into_iter()
                .find(|i| i.has_gapps)
                .context("Install a GApps image first")?;
            store.create(STORE, &image.name, DevicePreset::GalaxyS24Ultra)?
        }
        None => bail!("Open Google Play first"),
    };
    ensure!(
        config.data_template.is_none(),
        "play-store must be standalone"
    );
    match action {
        Setup::Import { .. } => unreachable!(),
        Setup::Store => {
            let DaemonResponse::InstanceList { instances } =
                send_daemon_request(&socket, &DaemonRequest::ListInstances)?
            else {
                bail!("Cannot check the Play Store instance");
            };
            let pid = match instances.iter().find(|g| g.id == STORE) {
                Some(g) if g.state == InstanceState::Running && g.recovery.is_none() => {
                    g.metrics.pid
                }
                None => boot(paths, cs, config)?,
                Some(g) if g.state == InstanceState::Stopped => boot(paths, cs, config)?,
                _ => bail!("Check play-store in All instances first"),
            };
            open_game(&socket, STORE, pid, game, Launch::Store)?;
            Ok(format!(
                "Install {} in play-store, then choose Import game in Game library.",
                game.name
            ))
        }
        Setup::Source => {
            let apks = installed_apks(paths, STORE, game)?;
            let id = format!("{}-master", game.id);
            let cfg = store.create_configured(
                &id,
                &config.image_name,
                DevicePreset::GalaxyS24Ultra,
                |cfg| {
                    cfg.display.dpi = 160;
                    cfg.resources.memory_max_mb = game.ram_mb;
                    cfg.resources.memory_high_mb = game.ram_mb * 3 / 4;
                    cfg.resources.cpu_quota_percent = game.cpu_percent;
                    cfg.extra_props
                        .insert("ro.dalvik.vm.native.bridge".into(), game.arm_bridge.clone());
                },
            )?;
            let stage = tempfile::Builder::new()
                .prefix("fd-apks-")
                .tempdir_in(paths.instance_data_dir(&id))?;
            for (index, mut apk) in apks.into_iter().enumerate() {
                let mut dst = File::create_new(stage.path().join(format!("{index:03}.apk")))?;
                std::io::copy(&mut apk, &mut dst)?;
            }
            let guest_dir = format!(
                "/data/{}",
                stage.path().file_name().unwrap().to_string_lossy()
            );
            let pid = boot(paths, cs, cfg)?;
            open_game(&socket, &id, pid, game, Launch::Install(&guest_dir))
                .with_context(|| format!("Check {id}. Source creation stopped after boot"))?;
            Ok(format!(
                "{} opened in {id}. Finish downloads, then press F6.",
                game.name
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fresh_source_transfers_splits_without_store_identity() {
        use std::{
            fs,
            io::{BufRead, BufReader, Write},
            os::unix::net::UnixListener,
        };
        let tmp = tempfile::tempdir().unwrap();
        let paths = FerroPaths::from_root(tmp.path().join("data"), tmp.path().join("run"));
        paths.ensure_base_dirs().unwrap();
        let store = InstanceStore::new(paths.clone());
        store
            .create(STORE, "image", DevicePreset::Pixel8Pro)
            .unwrap();
        let game = crate::game_profile::game_profiles()
            .iter()
            .find(|g| g.id == "summoners-war")
            .unwrap();
        let src = paths.instance_data_dir(STORE);
        let pkgdir = format!("app/~~abc/{}-123", game.package);
        fs::create_dir_all(src.join(&pkgdir)).unwrap();
        fs::write(src.join(&pkgdir).join("base.apk"), "apk").unwrap();
        fs::write(
            src.join(&pkgdir).join("split_config.arm64_v8a.apk"),
            "split",
        )
        .unwrap();
        fs::write(src.join(&pkgdir).join("other.apk"), "unlisted").unwrap();
        fs::write(src.join("accounts.db"), "private").unwrap();
        let sock = tmp.path().join("display");
        let _display = UnixListener::bind(&sock).unwrap();
        let cs = CompositorSettings {
            socket_name: sock.display().to_string(),
            ..Default::default()
        };
        fs::create_dir_all(&paths.runtime_dir).unwrap();
        let listener = UnixListener::bind(paths.daemon_socket()).unwrap();
        let target = paths.instance_data_dir("summoners-war-master");
        let data = target.clone();
        let daemon = std::thread::spawn(move || {
            for step in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                let request: DaemonRequest = serde_json::from_str(&line).unwrap();
                let reply = match (step, request) {
                    (0, DaemonRequest::Exec { instance_id, args }) => {
                        assert_eq!(instance_id, STORE);
                        assert_eq!(args.last().unwrap(), &game.package);
                        DaemonResponse::ExecOutput {
                            exit_code: 0,
                            stdout: format!(
                                "package:/data/{pkgdir}/base.apk\npackage:/data/{pkgdir}/split_config.arm64_v8a.apk\n"
                            ),
                            stderr: String::new(),
                        }
                    }
                    (1, DaemonRequest::StartInstance { config, .. }) => {
                        assert!(config.data_template.is_none());
                        assert_eq!(config.id, "summoners-war-master");
                        assert_eq!(config.resources.memory_max_mb, game.ram_mb);
                        assert_eq!(config.resources.cpu_quota_percent, game.cpu_percent);
                        assert_eq!(
                            config.extra_props["ro.dalvik.vm.native.bridge"],
                            game.arm_bridge
                        );
                        DaemonResponse::InstanceStatus {
                            instance: super::super::tests::status(
                                &config.id,
                                InstanceState::Running,
                            ),
                        }
                    }
                    (2, DaemonRequest::Exec { instance_id, args }) => {
                        assert_eq!(instance_id, "summoners-war-master");
                        assert_eq!(args[4], game.package);
                        assert_eq!(args[6], "install");
                        let staged = data.join(args[7].strip_prefix("/data/").unwrap());
                        assert_eq!(fs::read_dir(&data).unwrap().count(), 1);
                        assert_eq!(fs::read_dir(&staged).unwrap().count(), 2);
                        assert_eq!(fs::read(staged.join("000.apk")).unwrap(), b"apk");
                        assert_eq!(fs::read(staged.join("001.apk")).unwrap(), b"split");
                        DaemonResponse::ExecOutput {
                            exit_code: 0,
                            stdout: "Success\nStarting: Intent".into(),
                            stderr: String::new(),
                        }
                    }
                    _ => panic!("unexpected setup command"),
                };
                writeln!(stream, "{}", serde_json::to_string(&reply).unwrap()).unwrap();
            }
        });
        run(&paths, &cs, game, Setup::Source).unwrap();
        daemon.join().unwrap();
        assert_eq!(fs::read_dir(target).unwrap().count(), 0);
        assert_eq!(fs::read(src.join("accounts.db")).unwrap(), b"private");
    }

    #[test]
    fn only_apks_from_one_exact_installed_package_are_accepted() {
        let base = "package:/data/app/~~one==/com.test-TQ==/base.apk";
        let split = "package:/data/app/~~one==/com.test-TQ==/split_config.arm64_v8a.apk";
        assert_eq!(
            apk_paths(&format!("{base}\n{split}"), "com.test")
                .unwrap()
                .len(),
            2
        );
        for bad in [
            split,
            "",
            "package:/data/app/../com.test/base.apk",
            "package:/data/app/com.test.other-X/base.apk",
            "package:/data/data/com.test/base.apk",
        ] {
            assert!(apk_paths(bad, "com.test").is_err());
        }
        for other in [
            base,
            "package:/data/app/~~one==/com.test-TQ==/account.xml",
            "package:/data/app/com.test-other/split_config.apk",
        ] {
            assert!(apk_paths(&format!("{base}\n{other}"), "com.test").is_err());
        }
    }

    #[test]
    fn library_installs_once_per_revision_and_retries_failed_updates() {
        // Run the Android control flow with local stand-ins for the package manager
        // and activity manager. No APK, device, account or running guest is needed.
        use std::{fs, os::unix::fs::PermissionsExt};
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        fs::create_dir(dir.join("ferrodroid-apks")).unwrap();
        for file in ["0000.apk", "0001.apk"] {
            fs::write(dir.join("ferrodroid-apks").join(file), "apk").unwrap();
        }
        fs::write(dir.join("am"), "#!/bin/sh\necho 'Starting: Intent'\n").unwrap();
        fs::set_permissions(dir.join("am"), fs::Permissions::from_mode(0o700)).unwrap();
        let mocks = r#"
        PATH="$PWD:$PATH"
        getprop() { echo 1; }
        cmd() { echo 'com.test/.Main'; }
        pm() {
            if [ "$1" = path ]; then echo package:base.apk; return; fi
            echo "$@" >> installs
            test ! -f fail
        }
    "#;
        let script = format!("{mocks}\n{}", LAUNCH_SCRIPT.replace("/data/", "./"));
        let run = |hash| {
            Command::new("bash")
                .current_dir(dir)
                .args(["-c", &script, "launch", "com.test", "auto", "library", hash])
                .output()
                .unwrap()
                .status
                .code()
                .unwrap()
        };
        assert_eq!(run("v1"), 0);
        assert_eq!(run("v1"), 0);
        let log = fs::read_to_string(dir.join("installs")).unwrap();
        assert_eq!(log.lines().count(), 1);
        assert!(
            log.contains("--pkg com.test ./ferrodroid-apks/0000.apk ./ferrodroid-apks/0001.apk")
        );
        fs::write(dir.join("fail"), "").unwrap();
        assert_eq!(run("v2"), 125);
        let marker = dir.join("ferrodroid-installed");
        assert_eq!(fs::read_to_string(&marker).unwrap(), "v1");
        fs::remove_file(dir.join("fail")).unwrap();
        assert_eq!(run("v2"), 0);
        assert_eq!(fs::read_to_string(marker).unwrap(), "v2");
    }

    #[test]
    fn import_publishes_only_listed_apks_and_refuses_busy_updates() {
        use std::{
            fs,
            io::{BufRead, BufReader, Write},
            os::unix::net::UnixListener,
        };
        let tmp = tempfile::tempdir().unwrap();
        let paths = FerroPaths::from_root(tmp.path().join("data"), tmp.path().join("run"));
        paths.ensure_base_dirs().unwrap();
        let store = InstanceStore::new(paths.clone());
        store
            .create(STORE, "image", DevicePreset::Pixel8Pro)
            .unwrap();
        let game = crate::game_profile::by_package("com.plarium.raidlegends").unwrap();
        let data = paths.instance_data_dir(STORE);
        let rel = format!("app/~~abc/{}-123", game.package);
        let dir = data.join(&rel);
        fs::create_dir_all(&dir).unwrap();
        fs::write(data.join("credentials.db"), "private").unwrap();
        fs::write(dir.join("unlisted.apk"), "not requested").unwrap();
        let files = ["base.apk", "split_config.arm64_v8a.apk"];
        for name in files {
            if let Some(real) = std::env::var_os("FERRODROID_TEST_RAID_APKS") {
                fs::copy(Path::new(&real).join(name), dir.join(name)).unwrap();
            } else {
                fs::write(dir.join(name), name).unwrap();
            }
        }
        fs::create_dir_all(&paths.runtime_dir).unwrap();
        let listener = UnixListener::bind(paths.daemon_socket()).unwrap();
        let daemon = std::thread::spawn(move || {
            for step in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                let reply = match serde_json::from_str(&line).unwrap() {
                    DaemonRequest::Exec { instance_id, args } => {
                        assert_eq!(instance_id, STORE);
                        assert_eq!(args, ["pm", "path", "--user", "0", &game.package]);
                        DaemonResponse::ExecOutput {
                            exit_code: 0,
                            stdout: format!(
                                "package:/data/{rel}/{}\npackage:/data/{rel}/{}\n",
                                files[1], files[0]
                            ),
                            stderr: String::new(),
                        }
                    }
                    DaemonRequest::ListInstances => {
                        let mut instances =
                            vec![super::super::tests::status(STORE, InstanceState::Running)];
                        if step == 3 {
                            instances
                                .push(super::super::tests::status("player", InstanceState::Frozen));
                        }
                        DaemonResponse::InstanceList { instances }
                    }
                    _ => panic!("unexpected RPC"),
                };
                writeln!(stream, "{}", serde_json::to_string(&reply).unwrap()).unwrap();
            }
        });
        let import = |revision| {
            run(
                &paths,
                &CompositorSettings::default(),
                game,
                Setup::Import {
                    source: STORE.into(),
                    revision,
                },
            )
        };
        import(None).unwrap();
        let template = TemplateStore::new(paths.clone()).get("raid-clean").unwrap();
        let installers = template.data_base.join("ferrodroid-apks");
        assert_eq!(fs::read_dir(&template.data_base).unwrap().count(), 1);
        assert_eq!(fs::read_dir(&installers).unwrap().count(), 2);
        for (i, name) in files.iter().enumerate() {
            let path = installers.join(format!("{i:04}.apk"));
            assert!(
                Command::new("cmp")
                    .arg(path)
                    .arg(dir.join(name))
                    .status()
                    .unwrap()
                    .success()
            );
        }
        store
            .create_configured("player", "image", DevicePreset::Pixel8Pro, |c| {
                c.data_template = Some(template.name.clone())
            })
            .unwrap();
        let original_len = fs::metadata(dir.join(files[0])).unwrap().len();
        fs::write(dir.join(files[0]), "updated").unwrap();
        let err = import(template.installer_sha256).unwrap_err();
        assert!(err.to_string().contains("player"), "{err:#}");
        assert_eq!(
            fs::metadata(installers.join("0000.apk")).unwrap().len(),
            original_len
        );
        daemon.join().unwrap();
    }
}
