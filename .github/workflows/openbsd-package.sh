#!/usr/bin/env bash
#
# Build diode_send/diode_receive natively on OpenBSD and wrap them in a
# package that pkg_add(1) can install directly.
#
# Runs *inside* the cross-platform-actions OpenBSD VM (see release.yml).
#
# Usage: openbsd-package.sh <tag>      e.g. openbsd-package.sh v4.1.0rc1
#
# Output in dist/:
#   diode-<version>-openbsd<NN>.tgz        pkg_add(1)-installable package
#   diode_send-<arch>-openbsd-<X.Y>        bare binary
#   diode_receive-<arch>-openbsd-<X.Y>     bare binary
set -euo pipefail

TAG="${1:?usage: $0 <tag>}"
VERSION="${TAG#v}"

# packages-specs(7): the version must start with a digit; "rc" suffixes
# such as 4.1.0rc1 are valid.
if ! [[ "${VERSION}" =~ ^[0-9]+(\.[0-9]+)*(rc[0-9]+)?$ ]]; then
  echo "FATAL: '${VERSION}' is not a valid OpenBSD package version." >&2
  exit 1
fi

OS_VERSION="$(uname -r)"   # e.g. 8.0
ARCH="$(arch -s)"          # e.g. aarch64
# The OS release is encoded as a package flavor, so packages for different
# releases get distinct names (pkg_add requires file name == package name).
FLAVOR="openbsd${OS_VERSION//./}"
PKGNAME="diode-${VERSION}-${FLAVOR}"

ROOT="$(pwd)"
DIST="${ROOT}/dist"
FAKE="${DIST}/fake"
PLIST="${DIST}/PLIST"

echo "Building ${PKGNAME} on OpenBSD ${OS_VERSION}/${ARCH}"
uname -a

# Toolchain
if ! command -v cargo >/dev/null 2>&1; then
  sudo pkg_add -I rust
fi
rustc --version
cargo --version

# Build
cargo build --release --locked --package diode-send
cargo build --release --locked --package diode-receive --features arduino
ls -l target/release/diode_send target/release/diode_receive

# Fake root, laid out relative to / (prefix /usr/local)
rm -rf "${FAKE}"
install -d "${FAKE}/usr/local/bin" \
           "${FAKE}/usr/local/share/doc/diode" \
           "${FAKE}/etc/rc.d"
install -m 0755 target/release/diode_send    "${FAKE}/usr/local/bin/diode_send"
install -m 0755 target/release/diode_receive "${FAKE}/usr/local/bin/diode_receive"
install -m 0644 README.md INSTALL.md LICENSE "${FAKE}/usr/local/share/doc/diode/"
install -m 0555 etc/rc.d/diode_send          "${FAKE}/etc/rc.d/diode_send"
install -m 0555 etc/rc.d/diode_receive       "${FAKE}/etc/rc.d/diode_receive"

# Packing list, see pkg_create(1). Paths are relative to the prefix,
# @rcscript takes an absolute path and must come last (implicit @cwd).
cat > "${PLIST}" <<'EOF'
@bin bin/diode_receive
@bin bin/diode_send
share/doc/diode/
share/doc/diode/INSTALL.md
share/doc/diode/LICENSE
share/doc/diode/README.md
@rcscript /etc/rc.d/diode_receive
@rcscript /etc/rc.d/diode_send
EOF

# Record the shared libraries the binaries were linked against
# (@wantlib), so pkg_add refuses to install on an incompatible release.
WANTLIBS=()
while read -r lib; do
  WANTLIBS+=(-W "${lib}")
done < <(
  for b in diode_send diode_receive; do
    ldd "target/release/${b}" \
      | awk '$NF ~ /^\/usr\/lib\/lib[^\/]+\.so\.[0-9]+\.[0-9]+$/ { print $NF }'
  done \
    | sed -E 's|^/usr/lib/lib||; s|\.so\.|.|' \
    | sort -u
)
echo "wantlib: ${WANTLIBS[*]:-none}"

mkdir -p "${DIST}"
(
  cd "${DIST}"
  rm -f "${PKGNAME}.tgz"
  /usr/sbin/pkg_create -v \
    -A "${ARCH}" \
    -B "${FAKE}" \
    -p /usr/local \
    -D COMMENT="sender and receiver for a UDP data diode" \
    -D FULLPKGPATH=net/diode \
    -D HOMEPAGE="https://github.com/${GITHUB_REPOSITORY:-svenseeberg/data-diode}" \
    -d "-Transfers files and UDP packets through a unidirectional (fiber optic) link with forward error correction and hash verification. Contains diode_send, diode_receive (with Arduino LCD support) and rc.d(8) scripts." \
    -f "${PLIST}" \
    "${WANTLIBS[@]}" \
    "${PKGNAME}.tgz"
)

# Smoke test: the package must install, work and uninstall cleanly.
sudo pkg_add -D unsigned "${DIST}/${PKGNAME}.tgz"
pkg_info -f "${PKGNAME}"
/usr/local/bin/diode_send --help >/dev/null
/usr/local/bin/diode_receive --help >/dev/null
test -x /etc/rc.d/diode_send
test -x /etc/rc.d/diode_receive
sudo pkg_delete "${PKGNAME}"

# Bare binaries, named like the assets of earlier releases.
cp target/release/diode_send    "${DIST}/diode_send-${ARCH}-openbsd-${OS_VERSION}"
cp target/release/diode_receive "${DIST}/diode_receive-${ARCH}-openbsd-${OS_VERSION}"

rm -rf "${FAKE}" "${PLIST}"
ls -l "${DIST}"
