//! Package-scoped rules shared by capture, first boot, updates and the launcher.
use crate::template_store::validate_package_name;
use anyhow::{Result, ensure};
use serde::Deserialize;
use std::{
    path::{Path, PathBuf},
    sync::LazyLock,
};

#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Compatibility {
    Experimental,
    LaunchTested,
    SeparateIds,
}

impl Compatibility {
    pub fn label(self) -> &'static str {
        match self {
            Self::Experimental => "Experimental",
            Self::LaunchTested => "Launch tested",
            Self::SeparateIds => "Separate IDs verified",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GameProfile {
    #[serde(skip)]
    pub id: String,
    pub name: String,
    pub package: String,
    pub activity: String,
    pub status: Compatibility,
    pub player_id: Option<String>,
    pub ram_mb: u64,
    pub cpu_percent: u32,
    pub arm_bridge: String,
    pub(crate) private_external: Option<Vec<String>>,
    pub shared: Vec<String>,
    #[serde(default)]
    pub(crate) required_on_update: Vec<String>,
}

const BUILTIN: &[(&str, &str)] = include!(concat!(env!("OUT_DIR"), "/profiles.rs"));

pub fn game_profiles() -> &'static [GameProfile] {
    static GAMES: LazyLock<Vec<GameProfile>> = LazyLock::new(|| {
        let mut games = Vec::new();
        for &(id, raw) in BUILTIN {
            let profile = GameProfile::parse(id, raw)
                .unwrap_or_else(|e| panic!("invalid bundled game profile {id}: {e:#}"));
            assert!(
                !games
                    .iter()
                    .any(|g: &GameProfile| g.package == profile.package),
                "duplicate game package {}",
                profile.package
            );
            games.push(profile);
        }
        games
    });
    &GAMES
}

pub fn by_package(package: &str) -> Option<&'static GameProfile> {
    game_profiles().iter().find(|g| g.package == package)
}

fn valid_path(rule: &str, patterns: bool) -> bool {
    let literal = |s: &str| {
        !matches!(s, "" | "." | "..")
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
    };
    rule.split('/').enumerate().all(|(i, part)| {
        literal(part)
            || (patterns
                && i > 0
                && (matches!(part, "*" | "{hash32}" | "{version}")
                    || (part == "**" && i + 1 == rule.split('/').count())
                    || part.strip_prefix("*.").is_some_and(literal)))
    })
}

impl GameProfile {
    fn parse(id: &str, raw: &str) -> Result<Self> {
        let mut game: Self = toml::from_str(raw)?;
        ferrodroid_core::validation::validate_instance_id(id).map_err(anyhow::Error::msg)?;
        ferrodroid_core::validation::validate_instance_id(&format!("{id}-master"))
            .map_err(anyhow::Error::msg)?;
        game.id = id.to_owned();
        validate_package_name(&game.package)?;
        ensure!(
            game.package.contains('.') && !game.name.trim().is_empty(),
            "missing package or name"
        );
        if game.activity != "auto" {
            validate_package_name(game.activity.strip_prefix('.').unwrap_or(&game.activity))?;
        }
        ensure!(
            matches!(
                game.arm_bridge.as_str(),
                "libhoudini.so" | "libndk_translation.so"
            ),
            "unknown ARM bridge"
        );
        ensure!(
            (2048..=8192).contains(&game.ram_mb) && (1..=800).contains(&game.cpu_percent),
            "invalid resource limits"
        );
        for rel in game
            .private_external
            .iter()
            .flatten()
            .chain(&game.required_on_update)
        {
            ensure!(
                valid_path(rel, false),
                "invalid package-relative path {rel}"
            );
        }
        for rule in &game.shared {
            ensure!(valid_path(rule, true), "invalid shared rule {rule}");
        }
        if let Some(paths) = &game.private_external {
            ensure!(!paths.is_empty(), "empty private path list");
            for path in paths {
                ensure!(
                    !game.is_asset(Path::new(path), false) && !game.is_asset(Path::new(path), true),
                    "private path overlaps shared files: {path}"
                );
            }
        }
        Ok(game)
    }

    pub(crate) fn external(&self) -> PathBuf {
        Path::new("media/0/Android/data").join(&self.package)
    }

    /// Match an exact file or an ancestor of a declared asset. ** is only
    /// valid at the end and explicitly grants a complete resource tree.
    pub(crate) fn is_asset(&self, rel: &Path, directory: bool) -> bool {
        let Some(rel) = rel.to_str() else {
            return false;
        };
        self.shared.iter().any(|rule| {
            let mut pattern = rule.split('/');
            for name in rel.split('/') {
                let Some(part) = pattern.next() else {
                    return false;
                };
                match part {
                    "**" => return true,
                    "*" => (),
                    "{hash32}"
                        if name.len() == 32 && name.bytes().all(|c| c.is_ascii_hexdigit()) => {}
                    "{version}" if name.bytes().all(|c| c.is_ascii_digit() || c == b'.') => (),
                    suffix if suffix.starts_with("*.") && name.ends_with(&suffix[1..]) => (),
                    literal if literal == name && !literal.starts_with(['{', '*']) => (),
                    _ => return false,
                }
            }
            directory == pattern.next().is_some()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const SW: &str = include_str!("../game-profiles/summoners-war.toml");

    #[test]
    fn catalog_has_unique_packages_and_valid_defaults() {
        let games = game_profiles();
        for id in ["summoners-war", "epic7", "raid"] {
            let g = games.iter().find(|g| g.id == id).unwrap();
            assert_eq!(by_package(&g.package).unwrap().id, id);
        }
        assert!(by_package("com.plarium.raidlegends.other").is_none());
    }

    #[test]
    fn invalid_or_conflicting_rules_fail_closed() {
        for rule in [
            "/absolute",
            "files/../other",
            "files//path",
            "files/**/save",
            "**",
            "files/{typo}",
        ] {
            let bad = SW.replace("shared = []", &format!("shared = [{rule:?}]"));
            assert!(GameProfile::parse("test", &bad).is_err(), "{rule}");
        }
        for bad in [
            SW.replace("auto", "auto; id"),
            SW.replace("com.com2us", "../com2us"),
            SW.replace("4096", "0"),
            format!("{SW}\nunknown_key = true"),
            format!(
                "{}\nprivate_external = [\"files/save.db\"]",
                SW.replace("shared = []", "shared = [\"files/**\"]")
            ),
        ] {
            assert!(GameProfile::parse("test", &bad).is_err());
        }
    }

    #[test]
    fn filters_match_assets_and_their_parents_only() {
        let g = by_package("com.plarium.raidlegends").unwrap();
        let asset = |s: &str, d| g.is_asset(Path::new(s), d);
        assert!(asset("files", true));
        assert!(asset("files/Music.pck", false));
        assert!(!asset("files/Music.pck", true));
        assert!(!asset("files/Music.pck.db", false));
        assert!(!asset("files/UnityCache/Shared/Hero/secret/__info", false));
        assert!(!asset(
            "files/static-data/account/428ee16a35bd1d10a3929b287fa8d0fb",
            false
        ));
        assert!(!asset("files/static-data/12.00/abcdefgh", false));
    }
}
