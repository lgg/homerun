"""Smoke-check the actual desktop and CLI artifacts without accessing user data."""
import shutil
import os
import plistlib
import re
import subprocess
import sys
import tarfile
import tempfile
import zipfile
from pathlib import Path, PurePosixPath

RESOURCES = ("active.png", "error.png", "offline.png")
ROOT = Path(__file__).resolve().parents[2]


def run(*args, timeout=90, cwd=None):
    return subprocess.check_output([str(arg) for arg in args], text=True, timeout=timeout, cwd=cwd).strip()


def one(paths, description):
    matches = list(paths)
    if len(matches) != 1:
        raise RuntimeError(f"Expected exactly one {description}, found {len(matches)}")
    return matches[0]


def check_version(binary, expected):
    if not binary.is_file() or binary.stat().st_size == 0:
        raise RuntimeError(f"Missing packaged executable: {binary}")
    output = run(binary.resolve(), "--version", timeout=15)
    if output.split()[-1:] != [expected]:
        raise RuntimeError(f"Unexpected version from {binary}: {output}")


def check_resources(root):
    for name in RESOURCES:
        candidates = [p for p in root.rglob(name) if p.is_file() and p.stat().st_size > 0]
        if not any("notifications" in p.parts for p in candidates):
            raise RuntimeError(f"Missing bundled notification resource {name}")


def safe_name(name):
    path = PurePosixPath(name.replace("\\", "/"))
    return not path.is_absolute() and ".." not in path.parts and not re.match(r"^[A-Za-z]:", str(path))


def extract_zip(archive, dest):
    with zipfile.ZipFile(archive) as source:
        for entry in source.infolist():
            if not safe_name(entry.filename):
                raise RuntimeError("Unsafe ZIP member")
            if (entry.external_attr >> 16) & 0o170000 == 0o120000:
                raise RuntimeError("ZIP symlink is not allowed")
        source.extractall(dest)


def extract_cli_tar(archive, dest):
    # CLI release tarballs contain only regular files and directory entries.
    with tarfile.open(archive, "r:gz") as source:
        for entry in source.getmembers():
            if not safe_name(entry.name) or not (entry.isfile() or entry.isdir()):
                raise RuntimeError("Unsafe CLI tar member")
        source.extractall(dest, filter="data")


def check_daemon_startup(binary, expected, temp):
    directory = temp / ("daemon-" + str(len(list(temp.iterdir()))))
    result = run(binary.resolve(), "--package-smoke", directory, timeout=30)
    if f"HomeRun package smoke passed: {expected}" not in result.splitlines():
        raise RuntimeError("Packaged daemon did not confirm isolated native IPC startup")


def check_gui(executable, expected, temp, prefix=(), env=None):
    marker = temp / ("gui-" + str(len(list(temp.iterdir()))) + ".ready")
    command = [*map(str, prefix), str(executable.resolve()), "--package-smoke", str(marker)]
    subprocess.run(command, timeout=90, check=True, env=env)
    if not marker.is_file() or marker.read_text(encoding="utf-8") != expected:
        raise RuntimeError("Packaged GUI did not confirm React/WebView startup")


def check_tree(root, expected, windows=False, temp=None):
    extension = ".exe" if windows else ""
    daemon = one(root.rglob("homerund" + extension), "packaged daemon")
    check_version(daemon, expected)
    check_resources(root)
    if temp is not None:
        check_daemon_startup(daemon, expected, temp)


def windows(expected, temp):
    cli = temp / "cli"
    cli.mkdir()
    extract_zip(one(ROOT.glob("homerun-*.zip"), "CLI ZIP"), cli)
    for name in ("homerun.exe", "homerund.exe"):
        check_version(cli / name, expected)
    portable = temp / "portable"
    portable.mkdir()
    extract_zip(one(ROOT.glob("HomeRun_*_x64-portable.zip"), "portable ZIP"), portable)
    if not (portable / "HomeRun.exe").is_file() or not (portable / "HomeRun.exe").stat().st_size:
        raise RuntimeError("Missing portable desktop executable")
    check_tree(portable, expected, windows=True, temp=temp)
    check_gui(portable / "HomeRun.exe", expected, temp)
    bundle = ROOT / "apps/desktop/src-tauri/target/release/bundle"
    msi = one((bundle / "msi").glob("*.msi"), "MSI")
    nsis = one((bundle / "nsis").glob("*.exe"), "NSIS installer")
    # Administrative MSI extraction does not register/install the product.
    admin = temp / "msi"
    admin.mkdir()
    result = subprocess.run(
        ["msiexec.exe", "/a", str(msi.resolve()), "/qn", f"TARGETDIR={admin.resolve()}"],
        timeout=120, check=False,
    )
    if result.returncode != 0:
        raise RuntimeError(f"MSI administrative extraction failed: {result.returncode}")
    check_tree(admin, expected, windows=True, temp=temp)
    # NSIS archive extraction is a content check, not an installed-runtime test.
    nsis_dir = temp / "nsis"
    run("7z", "x", "-y", f"-o{nsis_dir}", nsis, timeout=120)
    check_tree(nsis_dir, expected, windows=True, temp=temp)
    # Check that a WebView2 runtime is available on this runner.
    run("powershell.exe", "-NoProfile", "-NonInteractive", "-Command",
        "$clients = @('HKLM:\\SOFTWARE\\Microsoft\\EdgeUpdate\\Clients',"
        "'HKLM:\\SOFTWARE\\WOW6432Node\\Microsoft\\EdgeUpdate\\Clients',"
        "'HKCU:\\SOFTWARE\\Microsoft\\EdgeUpdate\\Clients');"
        "$runtime = foreach ($key in $clients) { if (Test-Path $key) {"
        "Get-ChildItem $key | Get-ItemProperty | Where-Object { $_.name -match 'WebView2' -and $_.pv -and $_.pv -ne '0.0.0.0' } } };"
        "if (-not $runtime) { exit 1 }")


def linux(expected, temp):
    output = ROOT / "ci-output"
    cli = temp / "cli"
    cli.mkdir()
    extract_cli_tar(one(output.glob("homerun-*.tar.gz"), "CLI tarball"), cli)
    for name in ("homerun", "homerund"):
        check_version(cli / name, expected)
    deb = one(output.glob("*.deb"), "DEB")
    deps = run("dpkg-deb", "-f", deb, "Depends")
    if not re.search(r"\blibsecret-tools\b", deps):
        raise RuntimeError("DEB must declare the secret-tool prerequisite")
    deb_dir = temp / "deb"
    run("dpkg-deb", "-x", deb, deb_dir)
    check_tree(deb_dir, expected, temp=temp)
    desktop = one((deb_dir / "usr/bin").glob("homerun-app"), "DEB desktop executable")
    check_gui(desktop, expected, temp, prefix=("xvfb-run", "-a"))
    if shutil.which("secret-tool") is None:
        raise RuntimeError("Linux credential runtime prerequisite is missing")
    appimage = one(output.glob("*.AppImage"), "AppImage")
    image_dir = temp / "appimage"
    image_dir.mkdir()
    run(appimage.resolve(), "--appimage-extract", cwd=image_dir, timeout=120)
    check_tree(image_dir / "squashfs-root", expected, temp=temp)
    check_gui(appimage, expected, temp, prefix=("xvfb-run", "-a"), env={**os.environ, "APPIMAGE_EXTRACT_AND_RUN": "1"})


def macos(expected, temp, target):
    cli = temp / "cli"
    cli.mkdir()
    extract_cli_tar(one(ROOT.glob("homerun-*.tar.gz"), "CLI tarball"), cli)
    for name in ("homerun", "homerund"):
        check_version(cli / name, expected)
    bundle = ROOT / "apps/desktop/src-tauri/target" / target / "release/bundle"
    dmg = one((bundle / "dmg").glob("*.dmg"), "DMG")
    mount = temp / "dmg"
    mount.mkdir()
    run("hdiutil", "attach", "-readonly", "-nobrowse", "-mountpoint", mount, dmg, timeout=120)
    try:
        app = one(mount.glob("*.app"), "mounted application")
        with (app / "Contents/Info.plist").open("rb") as source:
            info = plistlib.load(source)
        if info.get("CFBundleShortVersionString") != expected:
            raise RuntimeError("DMG application version mismatch")
        if info.get("LSMinimumSystemVersion") not in ("13.0", "13.0.0"):
            raise RuntimeError("Unexpected declared minimum macOS version")
        executable = app / "Contents/MacOS" / info["CFBundleExecutable"]
        if not executable.is_file() or not executable.stat().st_size:
            raise RuntimeError("Missing DMG application executable")
        arch = "arm64" if target.startswith("aarch64") else "x86_64"
        run("lipo", "-verify_arch", arch, executable)
        check_tree(app, expected, temp=temp)
        check_gui(executable, expected, temp)
    finally:
        run("hdiutil", "detach", mount, timeout=60)


def main():
    if len(sys.argv) not in (2, 3):
        raise SystemExit("usage: smoke-packages.py vX.Y.Z [macOS target]")
    expected = sys.argv[1].removeprefix("v")
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", expected):
        raise RuntimeError("Invalid expected release version")
    with tempfile.TemporaryDirectory(prefix="hr-smoke-", dir="/tmp" if sys.platform == "darwin" else None) as directory:
        temp = Path(directory)
        if sys.platform == "win32":
            windows(expected, temp)
        elif sys.platform == "linux":
            linux(expected, temp)
        elif sys.platform == "darwin" and len(sys.argv) == 3:
            macos(expected, temp, sys.argv[2])
        else:
            raise RuntimeError("Unsupported package smoke platform")
    print("Packaged binary and resource smoke checks passed")


if __name__ == "__main__":
    main()
