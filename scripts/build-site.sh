#!/bin/sh
# Usage: build-site.sh DIR_WITH_DEBS OUTPUT_DIR
# Builds the signed apt repository and landing page for GitHub Pages. Signs
# with the secret key in the current GnuPG home.
set -eu
debs=$1 site=$2
root=$(cd "$(dirname "$0")/.." && pwd)
pool=pool/main/w/whatsapp-mcp-rust

mkdir -p "$site/deb/$pool"
cp "$debs"/*.deb "$site/deb/$pool/"
cp "$root/packaging/site/index.html" "$site/"
touch "$site/.nojekyll"
gpg --batch --armor --export > "$site/gpg.key"
gpg --batch --export > "$site/whatsapp-mcp-rust.gpg"

cd "$site/deb"
for arch in amd64 arm64; do
    dir=dists/stable/main/binary-$arch
    mkdir -p "$dir"
    apt-ftparchive --arch "$arch" packages pool > "$dir/Packages"
    test -s "$dir/Packages"
    gzip -9nk "$dir/Packages"
done
cd dists/stable
apt-ftparchive \
    -o APT::FTPArchive::Release::Origin=whatsapp-mcp-rust \
    -o APT::FTPArchive::Release::Label=whatsapp-mcp-rust \
    -o APT::FTPArchive::Release::Suite=stable \
    -o APT::FTPArchive::Release::Codename=stable \
    -o APT::FTPArchive::Release::Architectures="amd64 arm64" \
    -o APT::FTPArchive::Release::Components=main \
    release . > /tmp/Release.$$
mv /tmp/Release.$$ Release
chmod 644 Release
gpg --batch --yes --armor --detach-sign -o Release.gpg Release
gpg --batch --yes --clearsign -o InRelease Release
