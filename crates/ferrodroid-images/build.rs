// Bundle the same reviewed rules into CLI, daemon and launcher. Privileged
// operations never have to load executable instructions from a user's data root.
use std::{env, fs, path::PathBuf};

fn main() -> std::io::Result<()> {
    println!("cargo:rerun-if-changed=game-profiles");
    let mut files = fs::read_dir("game-profiles")?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<Result<Vec<_>, _>>()?;
    files.sort();
    let mut table = String::from("&[\n");
    for path in files
        .iter()
        .filter(|p| p.extension().is_some_and(|s| s == "toml"))
    {
        let id = path
            .file_stem()
            .unwrap()
            .to_str()
            .expect("UTF-8 profile ID");
        table.push_str(&format!(
            "({id:?}, include_str!({:?})),\n",
            path.canonicalize()?
        ));
    }
    table.push(']');
    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("profiles.rs"),
        table,
    )
}
