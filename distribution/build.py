"""Build desktop plugin ZIP and MCPB from downloaded, checksummed GitHub release archives.

Usage: python distribution/build.py DIRECTORY
DIRECTORY must contain the release's checksums.txt and its four native archives.
"""

import hashlib
import io
import json
from pathlib import Path
import sys
import tarfile
from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
TARGETS = ("aarch64-apple-darwin", "x86_64-apple-darwin", "x86_64-unknown-linux-gnu", "x86_64-pc-windows-msvc")


def build(directory):
    sums = {}
    for line in (directory / "checksums.txt").read_text(encoding="utf-8-sig").splitlines():
        if line.strip():
            digest, name = line.split()
            sums[name] = digest
    plugin_text = (HERE / "plugin.json").read_text(encoding="utf-8")
    plugin = json.loads(plugin_text)
    files = {
        "LICENSE": (ROOT / "LICENSE").read_text(encoding="utf-8").encode(),
        "assets/logo.png": (ROOT / "docs/assets/logo.png").read_bytes(),
        "launch.cjs": (HERE / "launch.cjs").read_text(encoding="utf-8").encode(),
    }
    for target in TARGETS:
        windows = "windows" in target
        exe = "retoken.exe" if windows else "retoken"
        archive = f"retoken-{target}." + ("zip" if windows else "tar.gz")
        content = (directory / archive).read_bytes()
        if hashlib.sha256(content).hexdigest() != sums[archive]:
            raise ValueError(f"Checksum mismatch: {archive}")
        if windows:
            with ZipFile(io.BytesIO(content)) as compressed:
                binary = compressed.read(exe)
        else:
            with tarfile.open(fileobj=io.BytesIO(content), mode="r:gz") as compressed:
                binary = compressed.extractfile(exe).read()
        files[f"bin/{target}/{exe}"] = binary

    bundle = {key: plugin[key] for key in ("name", "version", "description", "author", "license", "homepage")}
    bundle.update(manifest_version="0.3", display_name="ReToken", icon="assets/logo.png",
                  server={"type": "node", "entry_point": "launch.cjs", "mcp_config": {"command": "node", "args": ["${__dirname}/launch.cjs"]}})
    formats = {
        "retoken-desktop.zip": {
            "plugin.json": plugin_text.encode(),
            "mcp.json": (HERE / "mcp.json").read_text(encoding="utf-8").encode(),
        },
        "retoken.mcpb": {"manifest.json": json.dumps(bundle, indent=2).encode()},
    }
    for name, metadata in formats.items():
        with ZipFile(directory / name, "w") as output:
            for path, content in sorted((files | metadata).items()):
                entry = ZipInfo(path)
                entry.create_system = 3
                entry.external_attr = (0o100755 if path.startswith("bin/") else 0o100644) << 16
                output.writestr(entry, content, compress_type=ZIP_DEFLATED)


if __name__ == "__main__":
    build(Path(sys.argv[1]))
