#!/usr/bin/env bash
# Called only after the full gate succeeds in the disposable CI VM.
set -euo pipefail
cd "$(dirname -- "${BASH_SOURCE[0]}")/.."
repo_root=$PWD
commit=$(git rev-parse HEAD)
short=${commit:0:12}
version=$(python3 -c 'import tomllib; print(tomllib.load(open("Cargo.toml", "rb"))["workspace"]["package"]["version"])')
app_id=$(python3 -c 'import json; print(json.load(open("build-aux/flatpak/io.github.etf.axiomd.json"))["id"])')
output="${repo_root}/out/packages"
[[ ! -e "${output}" ]] || { echo 'Refusing to mix artifacts with an earlier run.' >&2; exit 1; }
mkdir -p "${output}" "${repo_root}/target"
topdir=$(mktemp -d "${repo_root}/target/ci-rpm-XXXXXXXX")
trap 'rm -rf -- "${topdir}"' EXIT
mkdir -p "${topdir}/SOURCES" "${topdir}/SPECS"
git archive --format=tar.gz --prefix="axiomd-${version}/" \
    -o "${topdir}/SOURCES/axiomd-${version}.tar.gz" HEAD
cp "${topdir}/SOURCES/axiomd-${version}.tar.gz" "${output}/axiomd-${version}-${short}-source.tar.gz"

# Keep snapshots below the corresponding stable Release=1 and distinguish every commit.
stamp=$(git show -s --format=%ct HEAD)
python3 - "${topdir}/SPECS/axiomd.spec" "${version}" "${stamp}" "${short}" <<'PY'
from pathlib import Path
import re
import sys
spec = Path('build-aux/rpm/axiomd.spec').read_text()
spec, count = re.subn(r'^Release:.*$', f'Release:        0.{sys.argv[3]}.git{sys.argv[4]}%{{?dist}}', spec, flags=re.M)
assert count == 1, 'expected one RPM Release field'
spec, count = re.subn(r'^Source0:.*$', f'Source0:        axiomd-{sys.argv[2]}.tar.gz', spec, flags=re.M)
assert count == 1, 'expected one RPM source archive'
Path(sys.argv[1]).write_text(spec)
PY
rpmbuild -ba --define "_topdir ${topdir}" "${topdir}/SPECS/axiomd.spec"
find "${topdir}/RPMS" "${topdir}/SRPMS" -name '*.rpm' \
    ! -name '*-debuginfo-*' ! -name '*-debugsource-*' -exec cp -t "${output}" {} +

# The pristine gate leaves this user installation built from git archive HEAD.
ref=$(flatpak info --user --show-ref "${app_id}")
branch=${ref##*/}
flatpak build-bundle --runtime-repo=https://dl.flathub.org/repo/flathub.flatpakrepo \
    "${HOME}/.local/share/flatpak/repo" \
    "${output}/${app_id}-${short}.flatpak" "${app_id}" "${branch}"
# Check the produced bundle can be imported; do not publish a broken export.
# build-import-bundle does not create the repository it imports into.
ostree init --repo="${topdir}/bundle-check" --mode=archive
flatpak build-import-bundle "${topdir}/bundle-check" "${output}/${app_id}-${short}.flatpak"
{
    printf 'commit=%s\nversion=%s\narchitecture=%s\n' "${commit}" "${version}" "$(uname -m)"
    printf 'Development artifacts; unsigned; not a stable release.\n'
    printf 'RPM target: '; rpm --eval '%{dist}'
    printf 'Flatpak ref: %s\n' "${ref}"
} >"${output}/BUILD.txt"
(cd "${output}" && sha256sum ./* >SHA256SUMS)
