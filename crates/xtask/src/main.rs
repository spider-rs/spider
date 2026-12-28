//! Release tools for this repo. Run them with `cargo xtask`.

mod crates;
mod packages;

use std::path::{Path, PathBuf};
use std::process::{exit, Command};

const USAGE: &str = "\
cargo xtask crates                   publish the crates to crates.io and push the tag
cargo xtask build TARGET...          build the Python and Node.js packages for these targets
cargo xtask check DIR                check that DIR holds every package, built from this commit
cargo xtask publish-pypi DIR         check, then upload the wheels
cargo xtask pack-npm DIR             check, then pack the npm packages
cargo xtask publish-npm CODE         publish what was packed, with a two-factor code

`build` writes to packages/dist, with a record of the source each file was built from.
Copy packages/dist from every machine into one folder for `check`. Publish the crates
first: the packages must match their version. A publish that stops can be run again.

A Linux build needs zig, cargo-zigbuild and maturin 1.17 or later. A Windows build on
another system needs cargo-xwin, and clang, clang-cl, llvm-lib and lld-link on PATH.";

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// The root of the repo.
pub fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the crate is in crates/xtask")
        .to_path_buf()
}

/// A command that runs in `dir`.
pub fn command(dir: &Path, name: &str, args: &[&str]) -> Command {
    // npm and npx are .cmd files on Windows.
    let script = cfg!(windows) && matches!(name, "npm" | "npx");
    let mut cmd = Command::new(if script {
        format!("{name}.cmd")
    } else {
        name.to_string()
    });
    cmd.current_dir(dir).args(args);
    cmd
}

/// Print a command and run it. A failure is an error.
pub fn run(cmd: &mut Command) -> Result<()> {
    println!("+ {cmd:?}");
    let status = cmd.status().map_err(|e| format!("{cmd:?}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{cmd:?} failed: {status}").into())
    }
}

/// Run a command and return what it prints. A failure is an error.
pub fn output(cmd: &mut Command) -> Result<String> {
    let out = cmd.output().map_err(|e| format!("{cmd:?}: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8(out.stdout)?)
    } else {
        Err(format!("{cmd:?} failed: {}", String::from_utf8_lossy(&out.stderr)).into())
    }
}

/// The first `version = "..."` in a TOML file.
pub fn toml_version(path: &Path) -> Result<String> {
    std::fs::read_to_string(path)?
        .lines()
        .find_map(|line| line.strip_prefix("version = \"")?.strip_suffix('"'))
        .map(str::to_string)
        .ok_or_else(|| format!("{} has no version", path.display()).into())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args.as_slice() {
        ["crates"] => crates::publish(),
        ["build", targets @ ..] if !targets.is_empty() => packages::build(targets),
        ["check", dir] => packages::check(Path::new(dir)).map(drop),
        ["publish-pypi", dir] => packages::publish_pypi(Path::new(dir)),
        ["pack-npm", dir] => packages::pack_npm(Path::new(dir)),
        ["publish-npm", code] => packages::publish_npm(code),
        _ => {
            eprintln!("{USAGE}");
            exit(2)
        }
    };
    if let Err(error) = result {
        eprintln!("error: {error}");
        exit(1)
    }
}
