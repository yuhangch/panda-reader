#!/usr/bin/env bash
# Build docs/public/updates/stable.json from release artifacts + checksums.txt.
#
# Usage:
#   generate-update-manifest.sh <version> <dist-dir> <output-json>
#
# version may include a leading "v". dist-dir must contain checksums.txt and the
# packaged installers that the in-app updater consumes.

set -euo pipefail

raw_version="${1:?version required}"
dist_dir="${2:?dist directory required}"
output="${3:?output path required}"
version="${raw_version#v}"
tag="v${version}"
base_url="https://github.com/yuhangch/panda-reader/releases/download/${tag}"
html_url="https://github.com/yuhangch/panda-reader/releases/tag/${tag}"
checksums="${dist_dir}/checksums.txt"

if [[ ! -f "${checksums}" ]]; then
  echo "missing ${checksums}" >&2
  exit 1
fi

hash_for() {
  local name="$1"
  awk -v name="${name}" '
    $2 == name || $2 == ("*" name) { print tolower($1); found=1; exit }
    END { if (!found) exit 1 }
  ' "${checksums}"
}

emit_asset() {
  local key="$1"
  local name="$2"
  local path="${dist_dir}/${name}"
  if [[ ! -f "${path}" ]]; then
    echo "required updater asset is missing: ${name}" >&2
    return 1
  fi
  local size
  size="$(wc -c < "${path}" | tr -d ' ')"
  if [[ ! "${size}" =~ ^[0-9]+$ ]] || (( size == 0 )); then
    echo "updater asset is empty or has an invalid size: ${name}" >&2
    return 1
  fi
  local sha
  if ! sha="$(hash_for "${name}")"; then
    echo "checksum is missing for updater asset: ${name}" >&2
    return 1
  fi
  if [[ ! "${sha}" =~ ^[0-9a-fA-F]{64}$ ]]; then
    echo "checksum is not a SHA-256 digest for updater asset: ${name}" >&2
    return 1
  fi
  printf '    "%s": {\n' "${key}"
  printf '      "name": "%s",\n' "${name}"
  printf '      "size": %s,\n' "${size}"
  printf '      "sha256": "%s",\n' "${sha}"
  printf '      "urls": [\n'
  printf '        "%s/%s"\n' "${base_url}" "${name}"
  printf '      ]\n'
  printf '    }'
}

assets=()
assets+=("$(emit_asset "windows-x86_64-setup" "panda-reader-${version}-windows-x86_64-setup.exe")")
assets+=("$(emit_asset "macos-arm64-zip" "panda-reader-${version}-macos-arm64.zip")")
assets+=("$(emit_asset "macos-x86_64-zip" "panda-reader-${version}-macos-x86_64.zip")")
assets+=("$(emit_asset "linux-x86_64-appimage" "panda-reader-${version}-linux-x86_64.AppImage")")

mkdir -p "$(dirname "${output}")"
{
  printf '{\n'
  printf '  "version": "%s",\n' "${version}"
  printf '  "channel": "stable",\n'
  printf '  "html_url": "%s",\n' "${html_url}"
  printf '  "assets": {\n'
  for index in "${!assets[@]}"; do
    printf '%s' "${assets[$index]}"
    if (( index < ${#assets[@]} - 1 )); then
      printf ','
    fi
    printf '\n'
  done
  printf '  }\n'
  printf '}\n'
} > "${output}"

python3 -m json.tool "${output}" >/dev/null
echo "wrote ${output}"
