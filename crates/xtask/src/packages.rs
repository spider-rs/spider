//! Builds, checks and publishes the Python and Node.js packages.

use crate::{command, output, root, run, toml_version, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

const NPM_ROOT: &str = "@spider-rs/spider-rs";
/// The oldest glibc the Linux builds support.
const GLIBC: (u32, u32) = (2, 28);
/// What the packages are built from. Other files can change after a build.
const SOURCE: [&str; 7] = [
    "Cargo.toml",
    "crates/spider",
    "crates/spider_agent",
    "crates/spider_agent_html",
    "crates/spider_agent_types",
    "packages/node",
    "packages/python",
];
/// What napi generates for the main npm package. It is the same on every platform.
const GENERATED: [&str; 2] = ["index.js", "index.d.ts"];

#[derive(Clone, Copy, PartialEq, Debug)]
enum Format {
    MachO,
    Elf,
    Pe,
}

struct Target {
    triple: &'static str,
    /// The npm platform.
    npm: &'static str,
    /// How the wheel's platform tag starts and ends, if there is a wheel.
    wheel: Option<(&'static str, &'static str)>,
    /// The format of the library and its CPU number.
    kind: (Format, u32),
}

const TARGETS: [Target; 7] = [
    Target {
        triple: "aarch64-apple-darwin",
        npm: "darwin-arm64",
        wheel: Some(("macosx_", "_arm64")),
        kind: (Format::MachO, 0x0100_000C),
    },
    Target {
        triple: "x86_64-apple-darwin",
        npm: "darwin-x64",
        wheel: Some(("macosx_", "_x86_64")),
        kind: (Format::MachO, 0x0100_0007),
    },
    Target {
        triple: "x86_64-unknown-linux-gnu",
        npm: "linux-x64-gnu",
        wheel: Some(("manylinux_2_28", "_x86_64")),
        kind: (Format::Elf, 62),
    },
    Target {
        triple: "aarch64-unknown-linux-gnu",
        npm: "linux-arm64-gnu",
        wheel: Some(("manylinux_2_28", "_aarch64")),
        kind: (Format::Elf, 183),
    },
    Target {
        triple: "x86_64-pc-windows-msvc",
        npm: "win32-x64-msvc",
        wheel: Some(("win", "_amd64")),
        kind: (Format::Pe, 0x8664),
    },
    Target {
        triple: "i686-pc-windows-msvc",
        npm: "win32-ia32-msvc",
        wheel: None,
        kind: (Format::Pe, 0x014C),
    },
    Target {
        triple: "aarch64-pc-windows-msvc",
        npm: "win32-arm64-msvc",
        wheel: None,
        kind: (Format::Pe, 0xAA64),
    },
];

fn node() -> PathBuf {
    root().join("packages/node")
}

fn python() -> PathBuf {
    root().join("packages/python")
}

fn text(path: &Path) -> Result<&str> {
    Ok(path.to_str().ok_or("the path is not UTF-8")?)
}

fn read_json(path: &Path) -> Result<Value> {
    let data = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(serde_json::from_slice(&data)?)
}

fn digest(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A hash of the committed source. An error when a source file has changed.
fn source() -> Result<String> {
    let root = root();
    let mut args = vec!["status", "--porcelain", "--"];
    args.extend(SOURCE);
    // `npm install` can rewrite this one.
    args.push(":!packages/node/package-lock.json");
    let changed = output(&mut command(&root, "git", &args))?;
    if !changed.is_empty() {
        return Err(format!("commit these changes first:\n{changed}").into());
    }
    let mut args = vec!["ls-tree", "-r", "HEAD"];
    args.extend(SOURCE);
    Ok(digest(
        output(&mut command(&root, "git", &args))?.as_bytes(),
    ))
}

/// The format and CPU of a native library.
fn binary_kind(data: &[u8]) -> Option<(Format, u32)> {
    let u16_at = |at: usize| Some(u16::from_le_bytes(data.get(at..at + 2)?.try_into().ok()?));
    let u32_at = |at: usize| Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?));
    if data.starts_with(b"\xcf\xfa\xed\xfe") {
        Some((Format::MachO, u32_at(4)?))
    } else if data.starts_with(b"\x7fELF") {
        Some((Format::Elf, u16_at(18)?.into()))
    } else if data.starts_with(b"MZ") {
        Some((Format::Pe, u16_at(u32_at(60)? as usize + 4)?.into()))
    } else {
        None
    }
}

/// The newest glibc a Linux library asks for.
fn newest_glibc(data: &[u8]) -> (u32, u32) {
    const TAG: &[u8] = b"GLIBC_";
    let mut newest = (0, 0);
    for (at, _) in data
        .windows(TAG.len())
        .enumerate()
        .filter(|(_, w)| *w == TAG)
    {
        let version: String = data[at + TAG.len()..]
            .iter()
            .map(|b| char::from(*b))
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        let mut parts = version.split('.').map(|n| n.parse().unwrap_or(0));
        newest = newest.max((parts.next().unwrap_or(0), parts.next().unwrap_or(0)));
    }
    newest
}

/// The wheels in `dir` for this version and platform.
fn wheels_in(dir: &Path, version: &str, tag: (&str, &str)) -> Result<Vec<PathBuf>> {
    let start = format!("spider_rs-{version}-cp39-abi3-{}", tag.0);
    let end = format!("{}.whl", tag.1);
    let mut found = vec![];
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.starts_with(&start) && name.ends_with(&end) {
            found.push(path);
        }
    }
    Ok(found)
}

/// Add the settings for a Windows build on another system, from cargo-xwin.
fn windows_env(cmd: &mut Command, triple: &str) -> Result<()> {
    let settings = output(&mut command(
        &root(),
        "cargo",
        &["xwin", "env", "--target", triple],
    ))?;
    for line in settings.lines() {
        let Some((name, value)) = line
            .strip_prefix("export ")
            .and_then(|l| l.split_once("=\""))
        else {
            continue;
        };
        let value = value.trim_end_matches("\";");
        if name.starts_with("CFLAGS") || name.starts_with("CXXFLAGS") {
            // On ARM, ring always uses clang, which does not know clang-cl's /imsvc.
            // Both accept this form.
            let flags: Vec<&str> = value.split(' ').collect();
            let mut out = String::new();
            let mut flags = flags.into_iter();
            while let Some(flag) = flags.next() {
                if flag == "/imsvc" {
                    let dir = flags.next().ok_or("/imsvc has no folder")?;
                    out += &format!("-Xclang -internal-isystem -Xclang {dir} ");
                } else {
                    out += &format!("{flag} ");
                }
            }
            cmd.env(name, out.trim_end());
        } else {
            cmd.env(name, value);
        }
    }
    Ok(())
}

pub fn build(triples: &[&str]) -> Result<()> {
    let targets = triples
        .iter()
        .map(|t| {
            TARGETS
                .iter()
                .find(|target| target.triple == *t)
                .ok_or_else(|| format!("unknown target {t}"))
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let built_from = source()?;
    let version = toml_version(&python().join("Cargo.toml"))?;
    let dist = root().join("packages/dist");
    fs::create_dir_all(&dist)?;
    run(&mut command(
        &node(),
        "npm",
        &["install", "--no-audit", "--no-fund", "--omit=optional"],
    ))?;
    let glibc = format!("{}.{}", GLIBC.0, GLIBC.1);
    for target in targets {
        let triple = target.triple;
        let library = dist.join(format!("spider-rs.{}.node", target.npm));
        let release = node().join("target").join(triple).join("release");
        let linux = triple.contains("linux");
        let mut files = vec![library.clone()];
        if linux {
            // Not `napi build --zig`: its wrapper drops the quotes in compiler flags.
            let zig_target = format!("{triple}.{glibc}");
            run(&mut command(
                &node(),
                "cargo-zigbuild",
                &["zigbuild", "--release", "--target", &zig_target],
            ))?;
            fs::copy(release.join("libspider_rs_spider_rs.so"), &library)?;
        } else if triple.contains("windows") && !cfg!(windows) {
            // Not `napi build`: it calls cargo-xwin, which sets its own flags again.
            let mut cmd = command(
                &node(),
                "cargo",
                &["build", "--release", "--target", triple],
            );
            windows_env(&mut cmd, triple)?;
            run(&mut cmd)?;
            fs::copy(release.join("spider_rs_spider_rs.dll"), &library)?;
        } else {
            run(&mut command(
                &node(),
                "npx",
                &[
                    "napi",
                    "build",
                    "--platform",
                    "--release",
                    "--target",
                    triple,
                ],
            ))?;
            fs::copy(
                node().join(format!("spider-rs.{}.node", target.npm)),
                &library,
            )?;
            for name in GENERATED {
                fs::copy(node().join(name), dist.join(name))?;
                files.push(dist.join(name));
            }
        }
        if let Some(tag) = target.wheel {
            let compatibility = format!("manylinux_{}_{}", GLIBC.0, GLIBC.1);
            let mut args = vec![
                "build",
                "--release",
                "--target",
                triple,
                "--out",
                text(&dist)?,
            ];
            if linux {
                args.extend(["--zig", "--compatibility", &compatibility]);
            }
            run(&mut command(&python(), "maturin", &args))?;
            files.extend(wheels_in(&dist, &version, tag)?);
        }
        let mut record = serde_json::Map::new();
        for file in files {
            let name = file
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or("the file has no name")?;
            record.insert(name.to_string(), digest(&fs::read(&file)?).into());
        }
        let record = json!({ "source": built_from, "files": record });
        fs::write(dist.join(format!("{triple}.json")), format!("{record:#}\n"))?;
    }
    Ok(())
}

/// Every place in `packages/` that is not at `version`.
pub fn version_problems(version: &str) -> Result<Vec<String>> {
    let npm_version = |path: PathBuf| -> Result<String> {
        Ok(read_json(&path)?["version"]
            .as_str()
            .unwrap_or("missing")
            .to_string())
    };
    let mut found = vec![
        (
            "python/Cargo.toml".to_string(),
            toml_version(&python().join("Cargo.toml"))?,
        ),
        (
            "python/pyproject.toml".to_string(),
            toml_version(&python().join("pyproject.toml"))?,
        ),
        (
            "node/Cargo.toml".to_string(),
            toml_version(&node().join("Cargo.toml"))?,
        ),
        (
            "node/package.json".to_string(),
            npm_version(node().join("package.json"))?,
        ),
    ];
    for target in &TARGETS {
        let name = format!("node/npm/{}/package.json", target.npm);
        found.push((
            name.clone(),
            npm_version(root().join("packages").join(name))?,
        ));
    }
    let mut problems: Vec<String> = found
        .into_iter()
        .filter(|(_, v)| v != version)
        .map(|(name, v)| format!("{name} is {v}, the crates are {version}"))
        .collect();
    let expected: serde_json::Map<String, Value> = TARGETS
        .iter()
        .map(|t| (format!("{NPM_ROOT}-{}", t.npm), version.into()))
        .collect();
    if read_json(&node().join("package.json"))?["optionalDependencies"] != Value::Object(expected) {
        problems.push(
            "node/package.json optionalDependencies do not list every platform at this version"
                .into(),
        );
    }
    Ok(problems)
}

/// What is wrong with one native library.
fn library_problems(name: &str, data: &[u8], target: &Target) -> Vec<String> {
    let mut problems = vec![];
    if binary_kind(data) != Some(target.kind) {
        problems.push(format!("{name} does not hold a {} library", target.triple));
    }
    if target.kind.0 == Format::Elf && newest_glibc(data) > GLIBC {
        problems.push(format!(
            "{name} needs a glibc newer than {}.{}",
            GLIBC.0, GLIBC.1
        ));
    }
    problems
}

/// Return the version and the wheels, or an error with every problem found.
pub fn check(dir: &Path) -> Result<(String, Vec<PathBuf>)> {
    let dir = dir.canonicalize()?;
    let built_from = source()?;
    let version = toml_version(&root().join("Cargo.toml"))?;
    let mut problems = version_problems(&version)?;
    let mut wheels = vec![];
    let mut generated = vec![];
    for target in &TARGETS {
        let record = read_json(&dir.join(format!("{}.json", target.triple))).unwrap_or(Value::Null);
        if record["source"] != built_from {
            problems.push(format!("{} was not built from this commit", target.triple));
        }
        for name in GENERATED {
            generated.extend(
                record["files"][name]
                    .as_str()
                    .map(|hash| (name, hash.to_string())),
            );
        }
        let name = format!("spider-rs.{}.node", target.npm);
        match fs::read(dir.join(&name)) {
            Err(_) => problems.push(format!("missing {name}")),
            Ok(data) => {
                problems.extend(library_problems(&name, &data, target));
                if record["files"][&name] != digest(&data) {
                    problems.push(format!("{name} is not the file that was built"));
                }
            }
        }
        let Some(tag) = target.wheel else { continue };
        let found = wheels_in(&dir, &version, tag)?;
        let [wheel] = found.as_slice() else {
            problems.push(format!(
                "expected one {} wheel for {version}, found {}",
                target.triple,
                found.len()
            ));
            continue;
        };
        let name = wheel
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("the wheel has no name")?;
        if record["files"][name] != digest(&fs::read(wheel)?) {
            problems.push(format!("{name} is not the file that was built"));
        }
        let mut zip = zip::ZipArchive::new(fs::File::open(wheel)?)?;
        let names = zip
            .file_names()
            .map(|n| Ok(n?.into_owned()))
            .collect::<Result<Vec<String>>>()?;
        let native: Vec<&String> = names
            .iter()
            .filter(|n| n.ends_with(".so") || n.ends_with(".pyd"))
            .collect();
        if let [library] = native.as_slice() {
            let mut data = vec![];
            zip.by_name(library)?.read_to_end(&mut data)?;
            problems.extend(library_problems(name, &data, target));
        } else {
            problems.push(format!("{name} holds {} libraries", native.len()));
        }
        if !names.iter().any(|n| n.ends_with(".pyi")) {
            problems.push(format!("{name} has no type stub"));
        }
        wheels.push(wheel.clone());
    }
    for name in GENERATED {
        let hash = fs::read(dir.join(name))
            .map(|data| digest(&data))
            .unwrap_or_default();
        if !generated.contains(&(name, hash)) {
            problems.push(format!("{name} is not a file that was built"));
        }
    }
    if !problems.is_empty() {
        return Err(format!("not ready to publish:\n  {}", problems.join("\n  ")).into());
    }
    println!(
        "{version}: {} npm platforms and {} wheels are ready",
        TARGETS.len(),
        wheels.len()
    );
    Ok((version, wheels))
}

/// Whether a registry has this version.
pub fn published(url: &str) -> Result<bool> {
    let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let args = [
        "-sS",
        "-m",
        "30",
        "-A",
        "spider-release",
        "-o",
        null,
        "-w",
        "%{http_code}",
        url,
    ];
    match output(&mut command(&root(), "curl", &args))?.trim() {
        "200" => Ok(true),
        "404" => Ok(false),
        status => Err(format!("{url} answered {status}").into()),
    }
}

fn need_the_crate(version: &str) -> Result<()> {
    if published(&format!("https://crates.io/api/v1/crates/spider/{version}"))? {
        Ok(())
    } else {
        Err(format!("publish spider {version} to crates.io first").into())
    }
}

pub fn publish_pypi(dir: &Path) -> Result<()> {
    let (version, wheels) = check(dir)?;
    need_the_crate(&version)?;
    let mut cmd = command(
        &root(),
        "maturin",
        &["upload", "--skip-existing", "--non-interactive"],
    );
    run(cmd.args(wheels))
}

/// Publish one packed npm package. A version that is already up is skipped.
fn send(name: &str, version: &str, file: &str, code: &str) -> Result<()> {
    let url = format!(
        "https://registry.npmjs.org/{}/{version}",
        name.replace('/', "%2F")
    );
    if published(&url)? {
        println!("{name} {version} is already published");
        return Ok(());
    }
    let mut cmd = command(&root(), "npm", &["publish", file, "--access", "public"]);
    output(cmd.env("npm_config_otp", code)).map_err(|e| {
        let refused = e.to_string().contains("EOTP");
        if refused {
            format!("{name}: npm refused the code, or it ran out")
        } else {
            format!("{name}: {e}")
        }
    })?;
    println!("{name} {version} is published");
    Ok(())
}

/// Where the packed npm packages wait for their upload.
fn packed() -> PathBuf {
    root().join("packages/dist/npm")
}

/// The npm packages of this version, and the file each one is packed in. The
/// main package is last.
fn npm_files(version: &str) -> Vec<(String, PathBuf)> {
    let file = |name: &str| {
        let name = name.trim_start_matches('@').replace('/', "-");
        packed().join(format!("{name}-{version}.tgz"))
    };
    TARGETS
        .iter()
        .map(|t| format!("{NPM_ROOT}-{}", t.npm))
        .chain([NPM_ROOT.to_string()])
        .map(|name| (name.clone(), file(&name)))
        .collect()
}

/// A code lasts about 30 seconds, so this runs before anyone asks for one.
pub fn pack_npm(dir: &Path) -> Result<()> {
    let (version, _) = check(dir)?;
    fs::create_dir_all(packed())?;
    for name in GENERATED {
        fs::copy(dir.join(name), node().join(name))?;
    }
    let mut folders = vec![];
    for target in &TARGETS {
        let folder = node().join("npm").join(target.npm);
        let library = format!("spider-rs.{}.node", target.npm);
        fs::copy(dir.join(&library), folder.join(&library))?;
        folders.push(folder);
    }
    folders.push(node());
    for (folder, (name, file)) in folders.iter().zip(npm_files(&version)) {
        let to = packed();
        let args = ["pack", "--ignore-scripts", "--pack-destination", text(&to)?];
        output(&mut command(folder, "npm", &args))?;
        if !file.exists() {
            return Err(format!("npm did not write {}", file.display()).into());
        }
        println!("packed {name} {version}");
    }
    Ok(())
}

pub fn publish_npm(code: &str) -> Result<()> {
    let version = toml_version(&root().join("Cargo.toml"))?;
    let files = npm_files(&version);
    if let Some((_, file)) = files.iter().find(|(_, file)| !file.exists()) {
        return Err(format!("run pack-npm first: there is no {}", file.display()).into());
    }
    need_the_crate(&version)?;
    let (main, platforms) = files.split_last().ok_or("there are no packages")?;
    let upload = |(name, file): &(String, PathBuf)| -> std::result::Result<(), String> {
        text(file)
            .and_then(|path| send(name, &version, path, code))
            .map_err(|e| e.to_string())
    };
    let failed: Vec<String> = std::thread::scope(|scope| {
        let uploads: Vec<_> = platforms
            .iter()
            .map(|package| scope.spawn(|| upload(package)))
            .collect();
        uploads
            .into_iter()
            .filter_map(|u| {
                u.join()
                    .unwrap_or_else(|_| Err("an upload stopped".into()))
                    .err()
            })
            .collect()
    });
    if !failed.is_empty() {
        return Err(format!("run it again with a new code:\n  {}", failed.join("\n  ")).into());
    }
    // Last, so that an install never finds the package without its binaries.
    upload(main).map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_kind_of_a_library() {
        let mut pe = vec![0; 80];
        pe[..2].copy_from_slice(b"MZ");
        pe[60] = 64;
        pe[68..70].copy_from_slice(&0xAA64u16.to_le_bytes());
        assert_eq!(binary_kind(&pe), Some((Format::Pe, 0xAA64)));
        let mut elf = vec![0; 20];
        elf[..4].copy_from_slice(b"\x7fELF");
        elf[18] = 183;
        assert_eq!(binary_kind(&elf), Some((Format::Elf, 183)));
        assert_eq!(
            binary_kind(b"\xcf\xfa\xed\xfe\x0c\0\0\x01"),
            Some((Format::MachO, 0x0100_000C))
        );
        assert_eq!(binary_kind(b"MZ"), None);
        assert_eq!(binary_kind(b"text"), None);
    }

    #[test]
    fn the_main_npm_package_is_last() {
        let files = npm_files("1.2.3");
        let end = |i: usize| files[i].1.file_name().unwrap().to_str().unwrap();
        assert_eq!(files.len(), 8);
        assert_eq!(end(0), "spider-rs-spider-rs-darwin-arm64-1.2.3.tgz");
        assert_eq!(end(7), "spider-rs-spider-rs-1.2.3.tgz");
    }

    #[test]
    fn finds_the_newest_glibc() {
        assert_eq!(
            newest_glibc(b"\0GLIBC_2.4\0GLIBC_2.28\0GLIBC_2.17\0"),
            (2, 28)
        );
        assert_eq!(newest_glibc(b"GLIBC_2.2.5\0GLIBC_PRIVATE"), (2, 2));
        assert_eq!(newest_glibc(b"nothing"), (0, 0));
    }

    #[test]
    fn every_package_is_at_the_version_of_the_crates() {
        let version = toml_version(&root().join("Cargo.toml")).unwrap();
        assert_eq!(version_problems(&version).unwrap(), Vec::<String>::new());
        assert!(!version_problems("0.0.0").unwrap().is_empty());
    }
}
