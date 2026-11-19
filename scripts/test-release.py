#!/usr/bin/env python3
"""Offline regression tests for release and installation scripts."""
import hashlib
import io
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import unittest

ROOT = Path(__file__).resolve().parent.parent


class ReleaseScripts(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="mindcode-release-test-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.env = os.environ.copy()
        for key in ("MINDCODE_VERSION", "MINDCODE_NO_VERIFY"):
            self.env.pop(key, None)
        self.env["MINDCODE_NO_VERIFY"] = "0"

    def run_script(self, script, *args, cwd=None):
        return subprocess.run(
            ["bash", str(script), *args], cwd=cwd, env=self.env,
            capture_output=True, text=True, errors="replace", timeout=30,
        )

    def install_fixture(self):
        target = subprocess.check_output(["rustc", "-vV"], text=True)
        target = next(line[6:] for line in target.splitlines() if line.startswith("host: "))
        base = self.root / "cli"
        release = base / "releases/v0.2.0"
        release.mkdir(parents=True)
        archive = release / f"mindcode-v0.2.0-{target}.tar.gz"
        data = b"#!/bin/sh\nprintf 'mindcode v0.2.0\\n'\n"
        with tarfile.open(archive, "w:gz") as tar:
            info = tarfile.TarInfo("mindcode")
            info.size, info.mode = len(data), 0o755
            tar.addfile(info, io.BytesIO(data))
        sums = release / "SHA256SUMS"
        sums.write_text(f"{hashlib.sha256(archive.read_bytes()).hexdigest()}  {archive.name}\n")
        (base / "VERSION").write_text("0.2.0\n")
        dest = self.root / "bin"
        dest.mkdir()
        (dest / "mindcode").write_bytes(b"old installation")
        self.env.update(MINDCODE_BASE_URL=base.as_uri(), MINDCODE_INSTALL_DIR=str(dest))
        return archive, sums, dest / "mindcode"

    def test_install_explicit_and_latest(self):
        self.install_fixture()
        for args in (("--version", "0.2.0"), ()):
            result = self.run_script(ROOT / "public/cli/install.sh", *args)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("mindcode v0.2.0", result.stdout)
        binary = Path(self.env["MINDCODE_INSTALL_DIR"]) / "mindcode"
        self.assertEqual((binary.parent / ".mindcode-install").read_text(),
                         f"mindcode-install-v1\ncurl\n{binary.resolve()}\n")

    def test_corrupt_archive_preserves_installation(self):
        archive, _, binary = self.install_fixture()
        with archive.open("ab") as file:
            file.write(b"corrupt")
        result = self.run_script(ROOT / "public/cli/install.sh", "--version", "0.2.0")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("校验和不匹配", result.stderr)
        self.assertNotIn("unbound variable", result.stderr)
        self.assertEqual(binary.read_bytes(), b"old installation")

    def test_missing_checksum_preserves_installation(self):
        _, sums, binary = self.install_fixture()
        sums.write_text("0  unrelated.tar.gz\n")
        result = self.run_script(ROOT / "public/cli/install.sh", "--version", "0.2.0")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("SHA256SUMS 中找不到", result.stderr)
        self.assertEqual(binary.read_bytes(), b"old installation")

    def test_install_argument_guards(self):
        self.install_fixture()
        for args in (("--version",), ("--dir",), ("--base-url",),
                     ("--version", "../0.2.0"), ("--version", "0.2.0/extra")):
            result = self.run_script(ROOT / "public/cli/install.sh", *args)
            self.assertNotEqual(result.returncode, 0, args)

    def test_duplicate_checksum_preserves_installation(self):
        _, sums, binary = self.install_fixture()
        sums.write_text(sums.read_text() * 2)
        result = self.run_script(ROOT / "public/cli/install.sh")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(binary.read_bytes(), b"old installation")

    def test_wrong_binary_version_preserves_installation(self):
        archive, sums, binary = self.install_fixture()
        data = b"#!/bin/sh\nprintf 'mindcode v0.1.0\n'\n"
        with tarfile.open(archive, "w:gz") as tar:
            info = tarfile.TarInfo("mindcode")
            info.size, info.mode = len(data), 0o755
            tar.addfile(info, io.BytesIO(data))
        sums.write_text(f"{hashlib.sha256(archive.read_bytes()).hexdigest()}  {archive.name}\n")
        result = self.run_script(ROOT / "public/cli/install.sh")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("程序版本不匹配", result.stderr)
        self.assertEqual(binary.read_bytes(), b"old installation")
        self.assertEqual(list(binary.parent.glob(".mindcode.*")), [])

    def test_archive_extra_member_preserves_installation(self):
        archive, sums, binary = self.install_fixture()
        with tarfile.open(archive, "w:gz") as tar:
            for name in ("mindcode", "../escaped"):
                info = tarfile.TarInfo(name)
                info.size = 1
                tar.addfile(info, io.BytesIO(b"x"))
        sums.write_text(f"{hashlib.sha256(archive.read_bytes()).hexdigest()}  {archive.name}\n")
        result = self.run_script(ROOT / "public/cli/install.sh")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(binary.read_bytes(), b"old installation")
        self.assertFalse((self.root / "escaped").exists())

    def test_symlink_destination_is_not_replaced(self):
        _, _, binary = self.install_fixture()
        original = binary.with_name("original")
        binary.rename(original)
        binary.symlink_to(original)
        result = self.run_script(ROOT / "public/cli/install.sh")
        self.assertNotEqual(result.returncode, 0)
        self.assertTrue(binary.is_symlink())
        self.assertEqual(original.read_bytes(), b"old installation")

    def test_directory_destination_preserves_contents_and_creates_no_record(self):
        _, _, binary = self.install_fixture()
        binary.unlink()
        binary.mkdir()
        preserved = binary / "keep"
        preserved.write_bytes(b"keep this directory")
        result = self.run_script(ROOT / "public/cli/install.sh")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("安装目标不是普通文件", result.stderr)
        self.assertNotIn("已安装到", result.stdout)
        self.assertEqual(list(binary.iterdir()), [preserved])
        self.assertEqual(preserved.read_bytes(), b"keep this directory")
        self.assertFalse((binary.parent / ".mindcode-install").exists())
        self.assertEqual(list(binary.parent.glob(".mindcode.*")), [])

    def release_fixture(self):
        for folder in ("scripts", "public/cli", "crates/mindcode-cli", "mock-bin"):
            (self.root / folder).mkdir(parents=True)
        shutil.copy(ROOT / "scripts/release.sh", self.root / "scripts/release.sh")
        for name in ("install.sh", "install.ps1"):
            shutil.copy(ROOT / "public/cli" / name, self.root / "public/cli" / name)
        (self.root / "public/cli/VERSION").write_text("0.1.0\n")
        (self.root / "Cargo.toml").write_text('[workspace]\n[workspace.package]\nversion = "0.2.0"\n')
        (self.root / "crates/mindcode-cli/Cargo.toml").write_text('version = "0.2.0"\n')
        cargo = self.root / "mock-bin/cargo"
        cargo.write_text('''#!/bin/bash
set -eu
printf '%s\\n' "$*" > "$MOCK_ROOT/cargo-args"
if [[ "${MOCK_FAIL:-0}" == 1 ]]; then exit 1; fi
while [[ $# -gt 0 ]]; do
  case "$1" in
    --target) target="$2"; shift 2 ;;
    --target-dir) out="$2"; shift 2 ;;
    *) shift ;;
  esac
done
mkdir -p "$out/$target/release"
printf '#!/bin/sh\\necho mindcode v0.2.0\\n' > "$out/$target/release/mindcode"
chmod +x "$out/$target/release/mindcode"
''')
        cargo.chmod(0o755)
        self.env.update(MOCK_ROOT=str(self.root), PATH=str(cargo.parent) + os.pathsep + self.env["PATH"])
        return self.root / "scripts/release.sh"

    def test_release_version_and_argument_guards(self):
        script = self.release_fixture()
        for args in (("9.9.9",), ("--out",), ("--target",),
                     ("--target", "x86_64-pc-windows-msvc")):
            result = self.run_script(script, *args, cwd=self.root)
            self.assertNotEqual(result.returncode, 0, args)
        self.assertFalse((self.root / "cargo-args").exists())
        self.assertEqual((self.root / "public/cli/VERSION").read_text(), "0.1.0\n")

    def test_release_from_other_directory_and_no_overwrite(self):
        script = self.release_fixture()
        args = ("--out", "output with spaces", "--target", "aarch64-apple-darwin")
        result = self.run_script(script, *args, cwd=self.root)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--locked", (self.root / "cargo-args").read_text())
        release = self.root / "output with spaces/cli/releases/v0.2.0"
        archive = next(release.glob("*.tar.gz"))
        self.assertEqual((release / "SHA256SUMS").read_text().split()[0],
                         hashlib.sha256(archive.read_bytes()).hexdigest())
        self.assertEqual((self.root / "public/cli/VERSION").read_text(), "0.2.0\n")
        self.assertNotEqual(self.run_script(script, *args, cwd=self.root).returncode, 0)

    def test_build_failure_does_not_publish(self):
        script = self.release_fixture()
        self.env["MOCK_FAIL"] = "1"
        result = self.run_script(script, "--target", "aarch64-apple-darwin", cwd=self.root)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(list((self.root / "dist/cli/releases").iterdir()), [])
        self.assertEqual((self.root / "public/cli/VERSION").read_text(), "0.1.0\n")

    def test_product_version_has_one_source(self):
        import tomllib
        workspace = tomllib.loads((ROOT / "Cargo.toml").read_text())
        version = workspace["workspace"]["package"]["version"]
        locked = {package["name"]: package["version"]
                  for package in tomllib.loads((ROOT / "Cargo.lock").read_text())["package"]
                  if "source" not in package}
        for member in workspace["workspace"]["members"]:
            package = tomllib.loads((ROOT / member / "Cargo.toml").read_text())["package"]
            with self.subTest(package=package["name"]):
                self.assertEqual(package["version"], {"workspace": True})
                self.assertEqual(locked[package["name"]], version)
        self.assertEqual((ROOT / "public/cli/VERSION").read_text().strip(), version)

    def test_windows_entry_has_no_download_or_install(self):
        script = (ROOT / "public/cli/install.ps1").read_text()
        self.assertIn('throw "', script)
        for operation in ("Invoke-WebRequest", "Invoke-RestMethod", "Copy-Item", "Expand-Archive"):
            self.assertNotIn(operation, script)


if __name__ == "__main__":
    unittest.main()
