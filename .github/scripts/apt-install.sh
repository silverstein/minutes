#!/usr/bin/env bash
# Install apt packages on a CI runner, tolerating the two ways this step fails
# on GitHub's Linux images.
#
# The first is a transient mirror or DNS error, which exits non-zero quickly.
# The second is apt blocking on a dpkg or apt lock still held by the runner's
# own unattended-upgrades, which does not exit at all: the step simply produces
# no further output and the job sits there until the six hour job timeout. On
# 2026-08-18 that held every Linux job on the repo for over half an hour at a
# stretch, across three separate pull requests, with no failure to react to.
#
# Both cases are handled the same way: bound each apt invocation with `timeout`
# so a hang becomes a failure, then retry with a widening pause.
set -euo pipefail

if [ "$#" -eq 0 ]; then
  echo "usage: $0 <package> [package...]" >&2
  exit 2
fi

# Rewrite Ubuntu archive URLs in apt source files (sources.list, deb822
# .sources, and mirror+file lists like /etc/apt/apt-mirrors.txt) to the
# probed working mirror. Covers archive/azure/security.ubuntu.com as well as
# mirrors.edge.kernel.org/ubuntu so a dead mirror left by an earlier rewrite
# or the base image never survives fallback selection.
rewrite_ubuntu_sources() {
  local target_mirror="$1"
  shift
  local ubuntu_rewrite
  ubuntu_rewrite="s#https?://((azure\\.archive|archive|security)\\.ubuntu\\.com|mirrors\\.edge\\.kernel\\.org)/ubuntu/?([[:space:]]|$)#${target_mirror}\\3#g"
  local source
  for source in "$@"; do
    [ -f "$source" ] || continue
    if [ "${APT_INSTALL_NO_SUDO:-0}" = "1" ]; then
      sed -E -i.bak "$ubuntu_rewrite" "$source"
      rm -f "${source}.bak"
    else
      sudo sed -E -i "$ubuntu_rewrite" "$source"
    fi
  done
}

if [ "${1:-}" = "--self-test" ]; then
  tmp_dir="$(mktemp -d)"
  trap 'rm -rf "$tmp_dir"' EXIT
  cat > "$tmp_dir/apt-mirrors.txt" <<'EOF'
https://mirrors.edge.kernel.org/ubuntu
http://azure.archive.ubuntu.com/ubuntu/
https://archive.ubuntu.com/ubuntu
http://security.ubuntu.com/ubuntu
EOF
  cat > "$tmp_dir/ubuntu.sources" <<'EOF'
Types: deb
URIs: https://mirrors.edge.kernel.org/ubuntu/
Suites: resolute resolute-updates
Components: main universe
EOF
  cat > "$tmp_dir/microsoft-prod.list" <<'EOF'
deb [arch=amd64] https://packages.microsoft.com/ubuntu/26.04/prod resolute main
EOF
  APT_INSTALL_NO_SUDO=1 rewrite_ubuntu_sources \
    "https://archive.ubuntu.com/ubuntu" \
    "$tmp_dir/apt-mirrors.txt" \
    "$tmp_dir/ubuntu.sources" \
    "$tmp_dir/microsoft-prod.list"
  if grep -q "mirrors\.edge\.kernel\.org\|azure\.archive\.ubuntu\.com\|security\.ubuntu\.com" "$tmp_dir/apt-mirrors.txt" "$tmp_dir/ubuntu.sources"; then
    echo "self-test failed: stale mirror remained after rewrite" >&2
    exit 1
  fi
  if [ "$(grep -c '^https://archive\.ubuntu\.com/ubuntu$' "$tmp_dir/apt-mirrors.txt")" -ne 4 ]; then
    echo "self-test failed: apt-mirrors.txt not normalized to target mirror" >&2
    cat "$tmp_dir/apt-mirrors.txt" >&2
    exit 1
  fi
  if ! grep -q '^URIs: https://archive\.ubuntu\.com/ubuntu$' "$tmp_dir/ubuntu.sources"; then
    echo "self-test failed: ubuntu.sources URI not rewritten" >&2
    cat "$tmp_dir/ubuntu.sources" >&2
    exit 1
  fi
  if ! grep -q 'https://packages\.microsoft\.com/ubuntu/26\.04/prod' "$tmp_dir/microsoft-prod.list"; then
    echo "self-test failed: unrelated third-party source was modified" >&2
    exit 1
  fi
  echo "apt-install.sh self-test passed"
  exit 0
fi

export DEBIAN_FRONTEND=noninteractive

# GitHub's Ubuntu image ships third-party apt sources (Google Chrome, Microsoft
# Edge) whose mirrors intermittently answer `apt-get update` with "Hash Sum
# mismatch" and take the whole update down with them; on 2026-09-09 that
# failed every Linux job across four pull requests three attempts in a row.
# Nothing this repo installs comes from those sources, so drop them first.
sudo rm -f /etc/apt/sources.list.d/google-chrome*.list \
  /etc/apt/sources.list.d/google-chrome*.sources \
  /etc/apt/sources.list.d/microsoft-edge*.list \
  /etc/apt/sources.list.d/microsoft-edge*.sources

# Hosted runners can lose the route to the configured Ubuntu archive. Select
# a reachable mirror over IPv4 before apt starts; apt still verifies Ubuntu's
# signed indexes using the existing keys. Probe time is bounded independently
# of the apt lock/retry limits below.
choose_ubuntu_mirror() {
  local codename="$1" mirror
  for mirror in \
    https://archive.ubuntu.com/ubuntu \
    http://azure.archive.ubuntu.com/ubuntu \
    http://archive.ubuntu.com/ubuntu \
    https://mirrors.edge.kernel.org/ubuntu; do
    if curl -4 --fail --silent --show-error --connect-timeout 5 --max-time 10 \
      --output /dev/null "$mirror/dists/$codename/InRelease"; then
      printf '%s\n' "$mirror"
      return 0
    fi
    echo "::warning::Ubuntu mirror probe failed: $mirror" >&2
  done
  echo "::error::No reachable Ubuntu archive mirror" >&2
  return 1
}

ubuntu_codename="$(awk -F= '/^VERSION_CODENAME=/ {gsub(/"/, "", $2); print $2}' /etc/os-release)"
ubuntu_mirror="$(choose_ubuntu_mirror "$ubuntu_codename")"
echo "::notice::Using Ubuntu mirror $ubuntu_mirror ($ubuntu_codename), with IPv4"
# Recent images use deb822 sources or mirror+file lists instead of sources.list.
rewrite_ubuntu_sources "$ubuntu_mirror" \
  /etc/apt/sources.list \
  /etc/apt/sources.list.d/*.list \
  /etc/apt/sources.list.d/*.sources \
  /etc/apt/apt-mirrors*.txt
apt_network=(-o Acquire::ForceIPv4=true -o Acquire::Retries=1 \
  -o Acquire::http::Timeout=15 -o Acquire::https::Timeout=15)

# Sized so all three attempts fit inside the twenty minute step backstop:
# 3 x (120 + 240) seconds of work plus 45 seconds of pauses is 18m45s. Without
# that the backstop would fire mid-retry and the third attempt would never run,
# which is the opposite of the point.
attempts=3
for attempt in $(seq 1 "${attempts}"); do
  if sudo timeout 120 apt-get "${apt_network[@]}" update \
    && sudo timeout 240 apt-get "${apt_network[@]}" install -y "$@"; then
    exit 0
  fi

  if [ "${attempt}" -lt "${attempts}" ]; then
    pause=$((attempt * 15))
    echo "::warning::apt attempt ${attempt} of ${attempts} failed or timed out, retrying in ${pause}s"
    sleep "${pause}"
    # Re-probe before retrying in case the selected mirror dropped out mid-run.
    if fresh_mirror="$(choose_ubuntu_mirror "$ubuntu_codename")"; then
      if [ "$fresh_mirror" != "$ubuntu_mirror" ]; then
        ubuntu_mirror="$fresh_mirror"
        echo "::notice::Switching Ubuntu mirror to $ubuntu_mirror ($ubuntu_codename) before retry"
        rewrite_ubuntu_sources "$ubuntu_mirror" \
          /etc/apt/sources.list \
          /etc/apt/sources.list.d/*.list \
          /etc/apt/sources.list.d/*.sources \
          /etc/apt/apt-mirrors*.txt
      fi
    fi
  fi
done

echo "::error::apt failed after ${attempts} attempts: $*"
exit 1
