"""Refresh the reviewed release pins, or build a bundle from them offline or in CI."""

import argparse
import gzip
import hashlib
import json
from pathlib import Path
import platform as host
import re
import stat
import subprocess
import sys
import tempfile
import tomllib
import zipfile

ROOT = Path(__file__).resolve().parents[1]
MANIFEST = ROOT / "kernels.toml"
BUNDLE = ROOT / "apps/desktop/src-tauri/bundled"
MAX_BINARY = 256 * 1024 * 1024
REPO = "MetaCubeX/mihomo"
MIHOMO_START = "# BEGIN GENERATED MIHOMO PINS\n"
MIHOMO_END = "# END GENERATED MIHOMO PINS\n"


def binary_digest(url, asset, member):
    # Compute the offline execution pin only after checking the entire archive.
    with tempfile.TemporaryDirectory() as folder:
        archive = Path(folder) / ("archive.zip" if member else "archive.gz")
        output = Path(folder) / "program"
        download(url, archive)
        unpack(archive, dict(sha256=asset["digest"][7:], size=asset["size"], member=member), output)
        with output.open("rb") as binary:
            return hashlib.file_digest(binary, "sha256").hexdigest()


def updated_manifest(tag, release):
    if (not re.fullmatch(r"v\d+\.\d+\.\d+", tag) or release["tag_name"] != tag
            or release["draft"] or release["prerelease"]):
        raise ValueError("expected the requested stable release")
    lines = ["[mihomo]", f'version = "{tag}"', f'repo = "{REPO}"', "bundled = true",
             "", "[mihomo.assets]"]
    for system, os_tag in [("windows", "windows"), ("macos", "darwin"), ("linux", "linux")]:
        for arch, suffix in [("x86_64", "amd64-compatible"), ("x86_64-v3", "amd64-v3"),
                             ("aarch64", "arm64")]:
            stem = f"mihomo-{os_tag}-{suffix}"
            ext = "zip" if system == "windows" else "gz"
            template = f"{stem}-{{ver}}.{ext}"
            name = template.format(ver=tag)
            url = release_url(REPO, tag, name)
            asset, = [a for a in release["assets"] if a["name"] == name]
            size = asset["size"]
            digest = asset.get("digest") or ""
            if (type(size) is not int or size <= 0 or not re.fullmatch(r"sha256:[a-f0-9]{64}", digest)
                    or asset["browser_download_url"] != url):
                raise ValueError(f"invalid release metadata for {name}")
            filename = f"{stem}.exe" if ext == "zip" else None
            member = f', member = "{filename}"' if filename else ""
            program = "zephyr-mihomo.exe" if filename else "zephyr-mihomo"
            pin = binary_digest(url, asset, filename)
            lines.append(f'{system}-{arch} = {{ name = "{template}", sha256 = "{digest[7:]}", '
                         f'size = {size}{member}, files = {{ "{program}" = "{pin}" }} }}')
    lines.extend(["", "[mihomo.geodata]", 'source = "MetaCubeX/meta-rules-dat"',
                  'files = ["geoip.dat", "geosite.dat", "Country.mmdb"]'])
    existing = MANIFEST.read_text(encoding="utf-8")
    if existing.count(MIHOMO_START) != 1 or existing.count(MIHOMO_END) != 1:
        raise ValueError("expected exactly one generated Mihomo block")
    before, _, rest = existing.partition(MIHOMO_START)
    _, end, after = rest.partition(MIHOMO_END)
    if not end:
        raise ValueError("expected the Mihomo end marker after its start")
    updated = before + MIHOMO_START + "\n".join(lines) + "\n" + MIHOMO_END + after
    original_values = tomllib.loads(existing)
    updated_values = tomllib.loads(updated)
    if updated_values.pop("mihomo")["version"] != tag:
        raise ValueError("Mihomo pin was not updated")
    original_values.pop("mihomo")
    if updated_values != original_values:
        raise ValueError("Mihomo refresh would change other kernel pins")
    return updated


def release_url(repo, tag, name):
    return f"https://github.com/{repo}/releases/download/{tag}/{name}"


def download(url, path):
    subprocess.run(["curl", "--fail", "--silent", "--show-error", "--location", "--proto", "=https",
                    "--retry", "3", "--output", str(path), "--", url], check=True)


def verify(path, expected, size=None):
    if size is not None and (size <= 0 or path.stat().st_size != size):
        raise ValueError(f"size mismatch for {path.name}")
    with path.open("rb") as source:
        if hashlib.file_digest(source, "sha256").hexdigest() != expected:
            raise ValueError(f"SHA-256 mismatch for {path.name}")


def copy_binary(source, output):
    with output.open("xb") as target:
        while block := source.read(1024 * 1024):
            if target.tell() + len(block) > MAX_BINARY:
                raise ValueError("oversized binary")
            target.write(block)
        if not target.tell():
            raise ValueError("empty binary")
    output.chmod(0o755)


def unpack(archive, asset, output):
    verify(archive, asset["sha256"], asset["size"])
    if archive.suffix == ".zip":
        with zipfile.ZipFile(archive) as package:
            entry, = package.infolist()
            if (entry.filename != asset["member"] or not re.fullmatch(r"[\w-]+\.exe", entry.filename)
                    or stat.S_ISLNK(entry.external_attr >> 16)):
                raise ValueError("unexpected Windows archive member")
            with package.open(entry) as binary:
                copy_binary(binary, output)
    else:
        with gzip.open(archive) as binary:
            copy_binary(binary, output)


def fetch_host_archive(directory, kind):
    """Fetch a pinned host archive for the installer and traffic tests."""
    system = {"Linux": "linux", "Windows": "windows", "Darwin": "macos"}[host.system()]
    arch = {"arm64": "aarch64", "aarch64": "aarch64", "x86_64": "x86_64",
            "amd64": "x86_64"}[host.machine().lower()]
    entry = tomllib.loads(MANIFEST.read_text(encoding="utf-8"))[kind]
    asset = entry["assets"][f"{system}-{arch}"]
    tag = entry["version"]
    name = asset["name"].format(ver=entry.get("asset_version", tag))
    bundled, repo, pattern = {
        "xray": (False, "XTLS/Xray-core", r"Xray-(linux|macos|windows)-(64|arm64-v8a)\.zip"),
        "sing-box": (False, "SagerNet/sing-box", r"sing-box-[a-zA-Z0-9._+-]+\.(zip|tar\.gz)"),
        "mihomo": (True, REPO, r"mihomo-[a-zA-Z0-9._+-]+\.(zip|gz)"),
    }[kind]
    if (entry["bundled"] is not bundled or entry["repo"] != repo
            or not re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+", tag)
            or not re.fullmatch(pattern, name)):
        raise ValueError("unexpected kernel release")
    directory.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=directory) as folder:
        path = Path(folder) / name
        download(release_url(entry["repo"], tag, name), path)
        verify(path, asset["sha256"], asset["size"])
        path.replace(directory / name)


def bundle(platform, arch):
    manifest = tomllib.loads(MANIFEST.read_text(encoding="utf-8"))
    if manifest["schema"] != 1 or [key for key, entry in manifest.items()
            if key != "schema" and entry.get("bundled")] != ["mihomo"]:
        raise ValueError("expected only bundled mihomo")
    system = {"ubuntu-22.04": "linux", "ubuntu-22.04-arm": "linux", "macos-latest": "macos",
              "windows-latest": "windows"}[platform]
    cpu = {"arm64": "aarch64", "x64": "x86_64"}[arch]
    kernel = manifest["mihomo"]
    asset = kernel["assets"][f"{system}-{cpu}"]
    tag = kernel["version"]
    name = asset["name"].format(ver=tag)
    if kernel["repo"] != REPO or not re.fullmatch(r"mihomo-[\w.-]+\.(zip|gz)", name):
        raise ValueError("unexpected release source")
    BUNDLE.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=BUNDLE.parent) as folder:
        stage = Path(folder)
        archive = stage / name
        print(f"Bundling {name}", flush=True)
        download(release_url(kernel["repo"], tag, name), archive)
        program = "zephyr-mihomo.exe" if system == "windows" else "zephyr-mihomo"
        unpack(archive, asset, stage / program)
        verify(stage / program, asset["files"][program])
        geo = kernel["geodata"]
        for filename in geo["files"]:
            if filename not in ("geoip.dat", "geosite.dat", "Country.mmdb"):
                raise ValueError("unexpected geodata filename")
            url = f'https://github.com/{geo["source"]}/releases/latest/download/{filename}'
            download(url, stage / filename)
            download(url + ".sha256sum", stage / "checksum")
            verify(stage / filename, (stage / "checksum").read_text().split()[0])
        for filename in [program, *geo["files"]]:
            (stage / filename).replace(BUNDLE / filename)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("update").add_argument("tag")
    commands.add_parser("fetch-host-extension").add_argument("directory", type=Path)
    commands.add_parser("fetch-host-mihomo").add_argument("directory", type=Path)
    commands.add_parser("fetch-host-xray").add_argument("directory", type=Path)
    build = commands.add_parser("bundle")
    build.add_argument("platform")
    build.add_argument("arch")
    args = parser.parse_args()
    if args.command == "update":
        content = updated_manifest(args.tag, json.load(sys.stdin))
        tomllib.loads(content)
        MANIFEST.write_text(content, encoding="utf-8", newline="\n")
    elif args.command == "fetch-host-extension":
        fetch_host_archive(args.directory, "sing-box")
    elif args.command == "fetch-host-mihomo":
        fetch_host_archive(args.directory, "mihomo")
    elif args.command == "fetch-host-xray":
        fetch_host_archive(args.directory, "xray")
    else:
        bundle(args.platform, args.arch)
