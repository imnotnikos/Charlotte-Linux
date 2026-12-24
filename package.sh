#!/bin/sh
# Builds dist/charlotte_<version>_amd64.deb, for Ubuntu 22.04 and newer and Linux Mint 21 and newer. Build the program first, with
# cargo build --release --locked, on the oldest system it should run on. LEVEL=1 packs faster, into a larger file.
set -eu
cd "$(dirname "$0")"
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
chmod 755 "$root"
home=$root/usr/lib/charlotte
mkdir -p "$root/DEBIAN" "$home" "$root/usr/bin" "$root/usr/share/applications" "$root/usr/share/doc/charlotte" \
    "$root/usr/share/icons/hicolor/256x256/apps"

# The program and the engine's files. Chromium's older sandbox needs a program with root's rights, so it stays out.
for file in target/release/*; do
    case $file in
        *.d | *.rlib | */chrome-sandbox | */CREDITS.html | */cef_app.h) ;;
        *) [ ! -f "$file" ] || cp -L "$file" "$home/" ;;
    esac
done
cp -rL target/release/locales "$home/"
strip --strip-unneeded "$home/charlotte" "$home"/*.so*
ln -s ../lib/charlotte/charlotte "$root/usr/bin/charlotte"

cp docs/icon.png "$root/usr/share/icons/hicolor/256x256/apps/charlotte.png"
cp LICENSE "$root/usr/share/doc/charlotte/copyright"
# The licenses of the engine, and of all libraries in the Linux version, each text once.
for file in CREDITS.html cef_app.h; do
    found=$(find target/release -name "$file" | head -1)
    [ -n "$found" ] || { echo "The engine's $file is missing." >&2; exit 1; }
    case $file in
        CREDITS.html) gzip -9n < "$found" > "$root/usr/share/doc/charlotte/engine-credits.html.gz" ;;
        *) sed '/^\/\//!q; s/^\/\/ \{0,1\}//' "$found" > "$root/usr/share/doc/charlotte/engine-license.txt" ;;
    esac
done
grep -q Redistribution "$root/usr/share/doc/charlotte/engine-license.txt"
cargo metadata --format-version 1 --locked --filter-platform x86_64-unknown-linux-gnu | python3 -c '
import json, pathlib, re, sys
texts = {}
print("Charlotte uses these libraries. The source code of each is at the address next to it.\n")
for p in sorted(json.load(sys.stdin)["packages"], key=lambda p: (p["name"], p["version"])):
    if p["name"] == "charlotte": continue
    print(p["name"], p["version"] + ",", str(p["license"]) + ",", p["repository"])
    for file in sorted(pathlib.Path(p["manifest_path"]).parent.iterdir()):
        if file.is_file() and re.match("LICEN[SC]E|COPYING|NOTICE|UNLICENSE", file.name, re.I):
            texts.setdefault(file.read_text("utf-8", "replace").replace("\r", "").strip(), {})[p["name"]] = 1
for text, names in texts.items(): print("\n" + "=" * 80 + "\n" + ", ".join(names) + "\n\n" + text)
' > "$root/usr/share/doc/charlotte/THIRD-PARTY.txt"
grep -q "^cef " "$root/usr/share/doc/charlotte/THIRD-PARTY.txt"
cat > "$root/usr/share/applications/charlotte.desktop" <<'END'
[Desktop Entry]
Type=Application
Name=Charlotte
GenericName=Web Browser
Comment=Browse the web
Exec=/usr/bin/charlotte %U
Icon=charlotte
StartupWMClass=charlotte
Categories=Network;WebBrowser;
MimeType=text/html;application/xhtml+xml;x-scheme-handler/http;x-scheme-handler/https;
Actions=private;

[Desktop Action private]
Name=New private window
Exec=/usr/bin/charlotte --private
END

# Newer systems only let programs with such a profile start a sandbox. Older ones can't read it, and don't need it.
cat > "$home/apparmor" <<'END'
abi <abi/4.0>,
include <tunables/global>
profile charlotte /usr/lib/charlotte/charlotte flags=(unconfined) {
  userns,
}
END
cat > "$root/DEBIAN/postinst" <<'END'
#!/bin/sh
set -e
if [ "$1" = configure ] && [ -e /etc/apparmor.d/abi/4.0 ]; then
    cp /usr/lib/charlotte/apparmor /etc/apparmor.d/charlotte
    if command -v apparmor_parser >/dev/null && [ -d /sys/kernel/security/apparmor ]; then
        apparmor_parser -r /etc/apparmor.d/charlotte || true
    fi
fi
END
cat > "$root/DEBIAN/postrm" <<'END'
#!/bin/sh
set -e
case $1 in remove | purge) rm -f /etc/apparmor.d/charlotte ;; esac
END
cat > "$root/DEBIAN/control" <<END
Package: charlotte
Version: $version
Architecture: amd64
Maintainer: imnotnikos <imnotnikos@users.noreply.github.com>
Installed-Size: $(du -sk "$root/usr" | cut -f1)
Section: web
Priority: optional
Provides: www-browser
Depends: libasound2t64 | libasound2, libatk-bridge2.0-0t64 | libatk-bridge2.0-0, libatk1.0-0t64 | libatk1.0-0, libatspi2.0-0t64 | libatspi2.0-0, libc6 (>= 2.35), libcairo2, libcups2t64 | libcups2, libdbus-1-3, libexpat1, libgbm1, libglib2.0-0t64 | libglib2.0-0, libnspr4, libnss3, libpango-1.0-0, libudev1, libx11-6, libxcb1, libxcomposite1, libxdamage1, libxext6, libxfixes3, libxkbcommon0, libxrandr2, xdg-utils
Recommends: fonts-liberation, libgtk-3-0t64 | libgtk-3-0, zenity
Description: Small web browser that is easy on memory
 Blocks ads and trackers, keeps passwords, and unloads tabs that you don't use.
END
chmod -R u=rwX,go=rX "$root"
chmod 755 "$root/DEBIAN/postinst" "$root/DEBIAN/postrm" "$home/charlotte"
mkdir -p dist
dpkg-deb --root-owner-group -Zxz "-z${LEVEL:-6}" --build "$root" "dist/charlotte_${version}_amd64.deb"
