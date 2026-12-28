"""Build, check and publish the Python and Node.js packages.

    python packages/release.py build TARGET [TARGET ...]   on each build machine
    python packages/release.py check DIR                   once all files are in DIR
    python packages/release.py publish DIR                 checks again, then uploads

`build` writes to packages/dist, with a record of the source each file was built
from. Copy every machine's packages/dist into one folder before `check`, which
refuses a file from other source than the commit it runs on. Publish the crates
first: the packages must match the version of the spider crate.

Linux builds need zig and cargo-zigbuild. The Linux arm64 wheel also needs a newer
maturin than 1.8.1, which stops at a linker flag it does not know. 1.17.2 works.

A publish that stops half way can be run again. It skips what is already up.
"""

import argparse
import hashlib
import json
import os
import pathlib
import re
import shutil
import struct
import subprocess
import sys
import urllib.error
import urllib.request
import zipfile

PACKAGES = pathlib.Path(__file__).resolve().parent
PYTHON = PACKAGES / "python"
NODE = PACKAGES / "node"
NPM_ROOT = "@spider-rs/spider-rs"

# Rust target: (npm platform, wheel platform or None, binary format and CPU)
TARGETS = {
    "aarch64-apple-darwin": ("darwin-arm64", r"macosx_\d+_\d+_arm64", ("macho", 0x0100000C)),
    "x86_64-apple-darwin": ("darwin-x64", r"macosx_\d+_\d+_x86_64", ("macho", 0x01000007)),
    "x86_64-unknown-linux-gnu": ("linux-x64-gnu", r"manylinux_2_28_x86_64", ("elf", 62)),
    "aarch64-unknown-linux-gnu": ("linux-arm64-gnu", r"manylinux_2_28_aarch64", ("elf", 183)),
    "x86_64-pc-windows-msvc": ("win32-x64-msvc", r"win_amd64", ("pe", 0x8664)),
    "i686-pc-windows-msvc": ("win32-ia32-msvc", None, ("pe", 0x014C)),
    "aarch64-pc-windows-msvc": ("win32-arm64-msvc", None, ("pe", 0xAA64)),
}
# The oldest glibc the Linux builds support.
GLIBC = "2.28"
# What the packages are built from. Other files can change after a build.
SOURCE = ["Cargo.toml", *(f"crates/spider{name}" for name in ("", "_agent", "_agent_html", "_agent_types")), "packages/node", "packages/python"]
# The build rewrites these. Only the copy that is published has to be clean.
GENERATED = [f"packages/node/{name}" for name in ("index.js", "index.d.ts", "package-lock.json")]


def run(*cmd, cwd=None, env=None):
    print("+", *cmd, flush=True)
    # npm and npx are .cmd files on Windows, so find the full name first.
    exe = shutil.which(str(cmd[0])) or sys.exit(f"{cmd[0]} is not installed")
    subprocess.run([exe, *map(str, cmd[1:])], cwd=cwd, check=True, env=env)


def windows_env(target):
    """The settings for a Windows build on another system, from cargo-xwin.

    It needs clang, clang-cl, llvm-lib and lld-link on PATH. On ARM, ring always
    uses clang, which does not know clang-cl's /imsvc, so use a form both accept."""
    out = subprocess.run(["cargo", "xwin", "env", "--target", target], check=True, capture_output=True, text=True).stdout
    env = dict(re.findall(r'^export (\w+)="(.*)";$', out, re.M))
    for name in env:
        if name.startswith(("CFLAGS", "CXXFLAGS")):
            env[name] = re.sub(r"/imsvc (\S+)", r"-Xclang -internal-isystem -Xclang \1", env[name])
    return {**os.environ, **env}


def toml_version(path):
    return re.search(r'^version = "(.+?)"', path.read_text(encoding="utf-8"), re.M).group(1)


def binary_kind(data):
    """The format and CPU of a native library."""
    if data[:4] == b"\xcf\xfa\xed\xfe":
        return "macho", struct.unpack_from("<I", data, 4)[0]
    if data[:4] == b"\x7fELF":
        return "elf", struct.unpack_from("<H", data, 18)[0]
    if data[:2] == b"MZ":
        return "pe", struct.unpack_from("<H", data, struct.unpack_from("<I", data, 60)[0] + 4)[0]
    return "unknown", 0


def source(ignore=()):
    """A hash of the committed source. Stops when a source file has changed."""

    def git(*args):
        return subprocess.run(["git", *args], cwd=PACKAGES.parent, check=True, capture_output=True).stdout

    changed = git("status", "--porcelain", "--", *SOURCE, *(f":!{path}" for path in ignore)).decode()
    if changed:
        sys.exit("commit these changes first:\n" + changed)
    files = git("ls-tree", "-r", "HEAD", *SOURCE).splitlines()
    # Tests are not part of a package, so a change to one needs no new build.
    files = [f for f in files if not re.search(rb"\t(.*/)?(tests|__test__)/", f)]
    return hashlib.sha256(b"\n".join(files)).hexdigest()


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def newest_glibc(data):
    """The newest glibc a Linux library asks for, as (2, minor)."""
    return max((tuple(map(int, v.split(b"."))) for v in re.findall(rb"GLIBC_(\d+\.\d+)", data)), default=(0, 0))


def build(targets):
    built_from = source(ignore=GENERATED)
    dist = PACKAGES / "dist"
    dist.mkdir(exist_ok=True)
    run("npm", "install", "--no-audit", "--no-fund", "--omit=optional", cwd=NODE)
    for target in targets:
        platform, wheel, _ = TARGETS[target]
        linux = "linux" in target
        env = windows_env(target) if "windows" in target and sys.platform != "win32" else None
        files = [dist / f"spider-rs.{platform}.node"]
        if linux:
            # Not `napi build --zig`: its wrapper drops the quotes in compiler flags.
            # The files napi generates are the same on every platform.
            run("cargo-zigbuild", "zigbuild", "--release", "--target", f"{target}.{GLIBC}", cwd=NODE)
            shutil.copy2(NODE / "target" / target / "release/libspider_rs_spider_rs.so", files[0])
        elif env:
            # Not `napi build`: it calls cargo-xwin, which sets its own flags again.
            run("cargo", "build", "--release", "--target", target, cwd=NODE, env=env)
            shutil.copy2(NODE / "target" / target / "release/spider_rs_spider_rs.dll", files[0])
        else:
            run("npx", "napi", "build", "--platform", "--release", "--target", target, cwd=NODE)
            shutil.copy2(NODE / files[0].name, files[0])
        if wheel:
            py = ["maturin", "build", "--release", "--target", target, "--out", dist]
            if linux:
                py += ["--zig", "--compatibility", "manylinux_" + GLIBC.replace(".", "_")]
            run(*py, cwd=PYTHON, env=env)
            files += wheels_in(dist, wheel)
        record = {"source": built_from, "files": {f.name: digest(f) for f in files}}
        (dist / f"{target}.json").write_text(json.dumps(record, indent=2) + "\n", encoding="utf-8")


def wheels_in(folder, platform):
    version = re.escape(toml_version(PYTHON / "Cargo.toml"))
    name = re.compile(rf"spider_rs-{version}-cp39-abi3-{platform}\.whl")
    return [f for f in folder.glob("*.whl") if name.fullmatch(f.name)]


def check(files):
    """Return the version and the wheels, or stop with every problem found."""
    problems = []
    built_from = source()
    version = toml_version(PACKAGES.parent / "Cargo.toml")
    root = json.loads((NODE / "package.json").read_text(encoding="utf-8"))
    versions = {
        "python/Cargo.toml": toml_version(PYTHON / "Cargo.toml"),
        "python/pyproject.toml": toml_version(PYTHON / "pyproject.toml"),
        "node/Cargo.toml": toml_version(NODE / "Cargo.toml"),
        "node/package.json": root["version"],
    }
    wheels = []
    expected = {f"{NPM_ROOT}-{platform}": version for platform, _, _ in TARGETS.values()}
    if root.get("optionalDependencies") != expected:
        problems.append("node/package.json optionalDependencies do not list every platform at this version")
    for target, (platform, wheel, kind) in TARGETS.items():
        manifest = NODE / "npm" / platform / "package.json"
        versions[f"node/npm/{platform}"] = json.loads(manifest.read_text(encoding="utf-8"))["version"]
        library = files / f"spider-rs.{platform}.node"
        record = files / f"{target}.json"
        record = json.loads(record.read_text(encoding="utf-8")) if record.is_file() else {"source": None, "files": {}}
        if record["source"] != built_from:
            problems.append(f"{target} was not built from this commit")

        def inspect(name, data):
            if binary_kind(data) != kind:
                problems.append(f"{name} does not hold a {target} library")
            if kind[0] == "elf" and newest_glibc(data) > tuple(map(int, GLIBC.split("."))):
                problems.append(f"{name} needs a glibc newer than {GLIBC}")

        if not library.is_file():
            problems.append(f"missing {library.name}")
        else:
            inspect(library.name, library.read_bytes())
            if digest(library) != record["files"].get(library.name):
                problems.append(f"{library.name} is not the file that was built")
        if wheel:
            found = wheels_in(files, wheel)
            if len(found) != 1:
                problems.append(f"expected one {target} wheel for {version}, found {len(found)}")
                continue
            wheels += found
            if digest(found[0]) != record["files"].get(found[0].name):
                problems.append(f"{found[0].name} is not the file that was built")
            with zipfile.ZipFile(found[0]) as z:
                native = [n for n in z.namelist() if n.endswith((".so", ".pyd"))]
                if len(native) != 1:
                    problems.append(f"{found[0].name} holds {len(native)} libraries")
                else:
                    inspect(found[0].name, z.read(native[0]))
                if not any(n.endswith("spider_rs.pyi") or n.endswith("__init__.pyi") for n in z.namelist()):
                    problems.append(f"{found[0].name} has no type stub")
    problems += [f"{name} is {v}, the spider crate is {version}" for name, v in versions.items() if v != version]
    if problems:
        sys.exit("not ready to publish:\n  " + "\n  ".join(problems))
    print(f"{version}: {len(TARGETS)} npm platforms and {len(wheels)} wheels are ready")
    return version, wheels


def published(url):
    try:
        request = urllib.request.Request(url, headers={"user-agent": "spider-release"})
        with urllib.request.urlopen(request, timeout=30):
            return True
    except urllib.error.HTTPError as e:
        if e.code == 404:
            return False
        raise


def publish(files):
    version, wheels = check(files)
    if not published(f"https://crates.io/api/v1/crates/spider/{version}"):
        sys.exit(f"publish spider {version} to crates.io first")
    run("npm", "whoami")
    run("maturin", "upload", "--skip-existing", "--non-interactive", *wheels)

    def npm(name, folder):
        if published(f"https://registry.npmjs.org/{name.replace('/', '%2F')}/{version}"):
            print(f"{name} {version} is already published")
        else:
            run("npm", "publish", "--access", "public", cwd=folder)

    for platform, _, _ in TARGETS.values():
        folder = NODE / "npm" / platform
        shutil.copy2(files / f"spider-rs.{platform}.node", folder)
        npm(f"{NPM_ROOT}-{platform}", folder)
    # Last, so that an install never finds the package without its binaries.
    npm(NPM_ROOT, NODE)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("build").add_argument("targets", nargs="+", choices=TARGETS, metavar="TARGET")
    for name in ("check", "publish"):
        commands.add_parser(name).add_argument("dir", type=pathlib.Path)
    args = parser.parse_args()
    if args.command == "build":
        build(args.targets)
    else:
        {"check": check, "publish": publish}[args.command](args.dir.resolve())
