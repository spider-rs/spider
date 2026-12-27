"""Build, check and publish the Python and Node.js packages.

    python packages/release.py build TARGET [TARGET ...]   on each build machine
    python packages/release.py check DIR                   once all files are in DIR
    python packages/release.py publish DIR                 checks again, then uploads

`build` writes to packages/dist. Copy every machine's packages/dist into one
folder before `check`. Publish the crates first: the packages are built from the
same commit, and their version must match the spider crate.

A publish that stops half way can be run again. It skips what is already up.
"""

import argparse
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
    "x86_64-unknown-linux-gnu": ("linux-x64-gnu", r"manylinux_\S*x86_64", ("elf", 62)),
    "aarch64-unknown-linux-gnu": ("linux-arm64-gnu", r"manylinux_\S*aarch64", ("elf", 183)),
    "x86_64-pc-windows-msvc": ("win32-x64-msvc", r"win_amd64", ("pe", 0x8664)),
    "i686-pc-windows-msvc": ("win32-ia32-msvc", None, ("pe", 0x014C)),
    "aarch64-pc-windows-msvc": ("win32-arm64-msvc", None, ("pe", 0xAA64)),
}
# The oldest glibc the Linux builds support.
GLIBC = "2.28"


def run(*cmd, cwd=None):
    print("+", *cmd, flush=True)
    # npm and npx are .cmd files on Windows, so find the full name first.
    exe = shutil.which(str(cmd[0])) or sys.exit(f"{cmd[0]} is not installed")
    subprocess.run([exe, *map(str, cmd[1:])], cwd=cwd, check=True)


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


def build(targets):
    dist = PACKAGES / "dist"
    dist.mkdir(exist_ok=True)
    run("npm", "install", "--no-audit", "--no-fund", "--omit=optional", cwd=NODE)
    for target in targets:
        platform, wheel, _ = TARGETS[target]
        linux = "linux" in target
        node = ["npx", "napi", "build", "--platform", "--release", "--target", target]
        if linux:
            node += ["--features", "vendored-openssl", "--zig", "--zig-abi-suffix", GLIBC]
        run(*node, cwd=NODE)
        shutil.copy2(NODE / f"spider-rs.{platform}.node", dist)
        if wheel:
            py = ["maturin", "build", "--release", "--target", target, "--out", dist]
            if linux:
                py += ["--zig", "--compatibility", "manylinux_" + GLIBC.replace(".", "_")]
            run(*py, cwd=PYTHON)


def check(files):
    """Return the version and the wheels, or stop with every problem found."""
    problems = []
    version = toml_version(PACKAGES.parent / "spider/Cargo.toml")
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
        if not library.is_file():
            problems.append(f"missing {library.name}")
        elif binary_kind(library.read_bytes()[:65536]) != kind:
            problems.append(f"{library.name} is not a {target} library")
        if wheel:
            name = re.compile(rf"spider_rs-{re.escape(version)}-cp39-abi3-{wheel}\.whl")
            found = [f for f in files.glob("*.whl") if name.fullmatch(f.name)]
            if len(found) != 1:
                problems.append(f"expected one {target} wheel for {version}, found {len(found)}")
                continue
            wheels += found
            with zipfile.ZipFile(found[0]) as z:
                native = [n for n in z.namelist() if n.endswith((".so", ".pyd"))]
                if len(native) != 1 or binary_kind(z.read(native[0])[:65536]) != kind:
                    problems.append(f"{found[0].name} does not hold a {target} library")
                if not any(n.endswith("spider_rs.pyi") or n.endswith("__init__.pyi") for n in z.namelist()):
                    problems.append(f"{found[0].name} has no type stub")
    problems += [f"{name} is {v}, the spider crate is {version}" for name, v in versions.items() if v != version]
    if problems:
        sys.exit("not ready to publish:\n  " + "\n  ".join(problems))
    print(f"{version}: {len(TARGETS)} npm platforms and {len(wheels)} wheels are ready")
    return version, wheels


def published(url):
    try:
        with urllib.request.urlopen(url, timeout=30):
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
