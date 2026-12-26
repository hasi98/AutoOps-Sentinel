#!/bin/sh
# Downloads the newest AutoOps Sentinel and installs it as a service:
#   curl -fsSL https://raw.githubusercontent.com/hasi98/AutoOps-Sentinel/main/scripts/install.sh | sudo sh
#
# The checksum catches a damaged download. It can't protect you if someone takes over the
# project's GitHub account, because they could replace the checksum too.
#
# Everything is inside main, called on the last line, so a script that arrives cut off does nothing.
set -eu

main() {
  releases=https://github.com/hasi98/AutoOps-Sentinel/releases/latest/download

  [ "$(uname -s)" = Linux ] || fail "This works only on a Linux server."
  [ "$(id -u)" = 0 ] || fail "This installs a system service, so run it with sudo: ... | sudo sh"
  [ -d /run/systemd/system ] || fail "This server doesn't use systemd, which the service needs."
  command -v sha256sum >/dev/null || fail "The program sha256sum is missing. Install coreutils first."

  case $(uname -m) in
    x86_64 | amd64) arch=x86_64 ;;
    aarch64 | arm64) arch=aarch64 ;;
    *) fail "There is no ready-made download for $(uname -m) processors. Build it from source instead." ;;
  esac
  asset=autoops-sentinel-linux-$arch

  umask 077
  dir=$(mktemp -d)
  trap 'rm -rf "$dir"' EXIT
  trap 'exit 1' HUP INT TERM

  echo "Downloading $asset..."
  download "$releases/SHA256SUMS" "$dir/SHA256SUMS" 1048576
  download "$releases/$asset" "$dir/$asset" 209715200

  expected=$(awk -v name="$asset" '$2 == name || $2 == "*" name { print $1; exit }' "$dir/SHA256SUMS")
  [ -n "$expected" ] || fail "The release has no checksum for $asset."
  actual=$(sha256sum "$dir/$asset")
  [ "${actual%% *}" = "$expected" ] || fail "The download is damaged: its checksum is wrong. Try again."

  chmod 700 "$dir/$asset"
  "$dir/$asset" -version >/dev/null 2>&1 ||
    fail "The program doesn't start here. If $dir forbids programs (noexec), try again with: ... | sudo TMPDIR=/root sh"
  # The rest of this script is still on the standard input.
  "$dir/$asset" install </dev/null
}

download() { # address, file, most bytes
  if command -v curl >/dev/null; then
    curl -fsSL --proto '=https' --proto-redir '=https' --tlsv1.2 --retry 3 --connect-timeout 15 \
      --max-time 900 --max-filesize "$3" -o "$2" "$1" || fail "Could not download $1"
  elif command -v wget >/dev/null; then
    wget -q --https-only --timeout=30 -O "$2" "$1" || fail "Could not download $1"
  else
    fail "Install curl first."
  fi
}

fail() {
  echo "error: $1" >&2
  exit 1
}

main "$@"
