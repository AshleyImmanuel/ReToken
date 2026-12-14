#!/usr/bin/env bash
# Install the verified official macOS CLI without sudo.
set -euo pipefail

if [[ "$(uname -s)" != Darwin ]]; then
  echo "This installer is for macOS only." >&2
  exit 1
fi

# A terminal running under Rosetta reports x86_64; prefer the native build.
if [[ "$(sysctl -n hw.optional.arm64 2>/dev/null || true)" == 1 ]]; then
  arch=aarch64
else
  case "$(uname -m)" in
    arm64) arch=aarch64 ;;
    x86_64) arch=x86_64 ;;
    *) echo "Unsupported Mac architecture." >&2; exit 1 ;;
  esac
fi

asset="retoken-${arch}-apple-darwin.tar.gz"
base=https://github.com/AshleyImmanuel/ReToken/releases
if [[ $# -gt 1 ]]; then
  echo "Usage: bash scripts/install-macos.sh [vMAJOR.MINOR.PATCH]" >&2
  exit 1
fi
if [[ $# -eq 1 ]]; then
  [[ "$1" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "Expected a stable version such as v1.3.2." >&2; exit 1; }
  base="$base/download/$1"
else
  # Pin both downloads to the same release, even if latest changes mid-install.
  url=$(curl --proto '=https' --proto-redir '=https' -fsSL -o /dev/null -w '%{url_effective}' "$base/latest")
  [[ "$url" =~ ^https://github\.com/AshleyImmanuel/ReToken/releases/tag/(v[0-9]+\.[0-9]+\.[0-9]+)$ ]] ||
    { echo "Could not resolve a stable ReToken release." >&2; exit 1; }
  base="$base/download/${BASH_REMATCH[1]}"
fi

work=$(mktemp -d)
pending=
cleanup() {
  if [[ -n "$pending" ]]; then rm -f "$pending"; fi
  rm -rf "$work"
}
trap cleanup EXIT
for f in "$asset" checksums.txt; do
  curl --proto '=https' --proto-redir '=https' -fsSL --retry 2 "$base/$f" -o "$work/$f"
done
(
  cd "$work"
  awk -v file="$asset" '$2 == file && length($1) == 64 && $1 !~ /[^[:xdigit:]]/ {print; n++} END {if (n != 1) exit 1}' checksums.txt > expected.sha
  shasum -a 256 -c expected.sha
  tar -xzf "$asset" retoken
)
version=$("$work/retoken" --version)
[[ "$version" == "retoken ${base##*/v}" ]] ||
  { echo "Archive version did not match the requested release: $version" >&2; exit 1; }

bin_dir="${RETOKEN_INSTALL_DIR:-$HOME/.local/bin}"
mkdir -p "$bin_dir"
if [[ -d "$bin_dir/retoken" ]]; then
  echo "Expected a file at $bin_dir/retoken, but found a directory." >&2
  exit 1
fi
pending=$(mktemp "$bin_dir/.retoken.XXXXXX")
install -m 755 "$work/retoken" "$pending"
mv -f "$pending" "$bin_dir/retoken"
pending=
printf 'Installed %s in %s\n' "$version" "$bin_dir/retoken"
if [[ "$(command -v retoken || true)" != "$bin_dir/retoken" ]]; then
  printf 'Add %s to PATH or use the absolute path above.\n' "$bin_dir"
fi
