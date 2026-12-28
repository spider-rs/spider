//! Publishes the crates and tags the release.

use crate::{command, output, packages, root, run, toml_version, Result};

/// In dependency order. The flag says whether cargo builds the crate before the upload.
const CRATES: [(&str, bool); 8] = [
    ("spider_agent_types", true),
    ("spider_agent_html", true),
    ("spider_agent", true),
    ("spider", false),
    ("spider_cli", false),
    ("spider_utils", false),
    ("spider_worker", false),
    ("spider_mcp", false),
];

pub fn publish() -> Result<()> {
    let root = root();
    let version = toml_version(&root.join("Cargo.toml"))?;
    let mut wrong = packages::version_problems(&version)?;
    // The crates depend on each other at the same version.
    let manifest = std::fs::read_to_string(root.join("Cargo.toml"))?;
    let pinned = format!("version = \"{version}\"");
    for line in manifest.lines().filter(|l| l.contains("path = \"crates/")) {
        if !line.contains(&pinned) {
            wrong.push(format!("not at {version}: {line}"));
        }
    }
    if !wrong.is_empty() {
        return Err(wrong.join("\n  ").into());
    }
    println!("publishing the crates at {version}");
    for (name, verify) in CRATES {
        if packages::published(&format!("https://crates.io/api/v1/crates/{name}/{version}"))? {
            println!("{name} {version} is already published");
            continue;
        }
        let mut args = vec!["publish", "-p", name];
        if !verify {
            args.push("--no-verify");
        }
        run(&mut command(&root, "cargo", &args))?;
    }
    // Pushing the tag runs release.yml, which creates the GitHub release.
    let tag = format!("v{version}");
    let reference = format!("refs/tags/{tag}");
    let git = |args: &[&str]| command(&root, "git", args);
    if !output(&mut git(&["ls-remote", "--tags", "origin", &reference]))?.is_empty() {
        println!("{tag} is already on origin");
        return Ok(());
    }
    if output(&mut git(&["tag", "--list", &tag]))?.is_empty() {
        run(&mut git(&["tag", "-a", &tag, "-m", &tag]))?;
    }
    run(&mut git(&["push", "origin", &reference]))
}
