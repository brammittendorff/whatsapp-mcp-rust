#!/bin/sh
# Usage: build-deb.sh BINARY VERSION ARCH OUTPUT_DIR
set -eu
binary=$1 version=$2 arch=$3 out=$4
root=$(cd "$(dirname "$0")/.." && pwd)
pkg=$(mktemp -d)
trap 'rm -rf "$pkg"' EXIT
chmod 755 "$pkg"

install -Dm755 "$binary" "$pkg/usr/bin/whatsapp-mcp"
for unit in "$root"/packaging/systemd/*; do
    install -Dm644 "$unit" "$pkg/usr/lib/systemd/user/$(basename "$unit")"
done
install -Dm644 "$root/packaging/whatsapp-mcp-setup.desktop" "$pkg/usr/share/applications/whatsapp-mcp-setup.desktop"
install -Dm644 "$root/LICENSE" "$pkg/usr/share/doc/whatsapp-mcp-rust/copyright"
install -Dm644 "$root/README.md" "$pkg/usr/share/doc/whatsapp-mcp-rust/README.md"

# The newest glibc symbol in the binary decides which systems can run it.
glibc=$(objdump -T "$binary" | grep -o 'GLIBC_[0-9.]*' | sed 's/GLIBC_//' | sort -V | tail -1)

mkdir "$pkg/DEBIAN"
cat > "$pkg/DEBIAN/control" <<EOF
Package: whatsapp-mcp-rust
Version: $version
Architecture: $arch
Maintainer: Bram Mittendorff <7221583+brammittendorff@users.noreply.github.com>
Section: net
Priority: optional
Depends: libc6 (>= $glibc), libgcc-s1
Installed-Size: $(du -sk "$pkg/usr" | cut -f1)
Homepage: https://github.com/brammittendorff/whatsapp-mcp-rust
Description: WhatsApp MCP server with local storage
 Lets MCP clients such as Claude read and send WhatsApp messages. Messages
 are kept in a local SQLite database. Unofficial; not affiliated with WhatsApp.
EOF
cat > "$pkg/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
# $2 is the previous version: only explain the setup on a first install.
if [ "$1" = configure ] && [ -z "$2" ]; then
    echo "Open \"Set up WhatsApp MCP\" from your applications to link your phone and"
    echo "connect Claude and ChatGPT. Or run this as your normal user, not as root:"
    echo "  whatsapp-mcp setup"
fi
EOF
chmod 755 "$pkg/DEBIAN/postinst"
mkdir -p "$out"
dpkg-deb --root-owner-group --build "$pkg" "$out/whatsapp-mcp-rust_${version}_${arch}.deb"
