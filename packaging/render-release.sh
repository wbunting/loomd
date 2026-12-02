#!/usr/bin/env bash
# Render the Homebrew formula and the stable AUR package for a tagged release.
#
#   packaging/render-release.sh 0.1.0 /path/to/output
#
# Downloads the GitHub source tarball for tag v<version>, pins its SHA-256, and writes:
#   <output>/homebrew/Formula/loomd.rb   -> copy into the wbunting/homebrew-loomd tap
#   <output>/aur/loomd/PKGBUILD          -> push with .SRCINFO to the AUR "loomd" repo
#   <output>/aur/loomd/.SRCINFO
# The tag must already exist: release checksums are never skipped.
set -euo pipefail

version=${1:?usage: render-release.sh <version> <output-dir>}
out=${2:?usage: render-release.sh <version> <output-dir>}
version=${version#v}
repo_url=https://github.com/wbunting/loomd
tarball_url="$repo_url/archive/refs/tags/v$version.tar.gz"

scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
curl -fsSL --retry 3 -o "$scratch/source.tar.gz" "$tarball_url"
sha256=$(sha256sum "$scratch/source.tar.gz" | cut -d' ' -f1)

mkdir -p "$out/homebrew/Formula" "$out/aur/loomd"

cat >"$out/homebrew/Formula/loomd.rb" <<EOF
class Loomd < Formula
  desc "Rust TUI, headless CLI, and ACP proxy for native AI coding agents"
  homepage "$repo_url"
  url "$tarball_url"
  sha256 "$sha256"
  license "GPL-3.0-or-later"
  head "$repo_url.git", branch: "main"

  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args(path: "crates/loomd-cli")
    doc.install "config.example.toml"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/loomd --version")
    assert_match "[defaults]", shell_output("#{bin}/loomd init --stdout")
  end
end
EOF

cat >"$out/aur/loomd/PKGBUILD" <<EOF
# Maintainer: Will Bunting
pkgname=loomd
pkgver=$version
pkgrel=1
pkgdesc='Rust TUI, headless CLI, and ACP proxy for native AI coding agents'
arch=('x86_64' 'aarch64')
url='$repo_url'
license=('GPL-3.0-or-later')
depends=('glibc' 'libgcc')
makedepends=('cargo')
conflicts=('loomd-git')
source=("\$pkgname-\$pkgver.tar.gz::\$url/archive/refs/tags/v\$pkgver.tar.gz")
sha256sums=('$sha256')

prepare() {
  cd "\$pkgname-\$pkgver"
  cargo fetch --locked
}

build() {
  cd "\$pkgname-\$pkgver"
  CARGO_TARGET_DIR=target cargo build --frozen --release -p loomd-cli --bin loomd
}

check() {
  cd "\$pkgname-\$pkgver"
  target/release/loomd --version
  target/release/loomd init --stdout >/dev/null
}

package() {
  cd "\$pkgname-\$pkgver"
  install -Dm755 target/release/loomd "\$pkgdir/usr/bin/loomd"
  install -Dm644 config.example.toml "\$pkgdir/usr/share/doc/loomd/config.example.toml"
}
EOF

if command -v makepkg >/dev/null; then
  (cd "$out/aur/loomd" && makepkg --printsrcinfo >.SRCINFO)
else
  echo "makepkg not found: generate .SRCINFO on Arch with 'makepkg --printsrcinfo'" >&2
fi

echo "v$version sha256=$sha256"
echo "wrote $out/homebrew/Formula/loomd.rb and $out/aur/loomd/"
