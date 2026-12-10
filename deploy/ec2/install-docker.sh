#!/usr/bin/env bash
# One-time host setup for the wedding game API on Ubuntu 24.04 LTS (EC2, ap-south-1).
#   - Docker Engine + the compose plugin, from Docker's official apt repository, started at boot
#   - adds you (the sudo user) to the docker group
#   - a 2 GB swapfile when RAM is under 3 GB (the Rust build runs inside `docker build`)
#   - checks the clock is synchronised
# Safe to run again: every step checks before it changes anything.
# Usage, from deploy/ec2:  sudo bash install-docker.sh
set -euo pipefail

step() { printf '\n==> %s\n' "$*"; }
warn() { printf 'WARNING: %s\n' "$*" >&2; }

if [[ ${EUID} -ne 0 ]]; then
  echo "Run it with sudo: sudo bash install-docker.sh" >&2
  exit 1
fi

# shellcheck source=/dev/null
. /etc/os-release
if [[ ${ID:-} != ubuntu ]]; then
  warn "written for Ubuntu 24.04; this is ${PRETTY_NAME:-an unknown system}"
fi
CODENAME="${UBUNTU_CODENAME:-${VERSION_CODENAME:-noble}}"
TARGET_USER="${SUDO_USER:-}"
export DEBIAN_FRONTEND=noninteractive

step "Base tools (curl, git, sqlite3 to open backups, htop)"
apt-get update -y
apt-get install -y ca-certificates curl git sqlite3 htop

step "Docker Engine + compose plugin (Docker's apt repository)"
if command -v docker >/dev/null 2>&1 && docker compose version >/dev/null 2>&1; then
  echo "Already installed: $(docker --version)"
else
  # Ubuntu's own docker.io packages clash with Docker's; remove any that are installed.
  for pkg in docker.io docker-doc docker-compose docker-compose-v2 podman-docker containerd runc; do
    if dpkg -s "$pkg" >/dev/null 2>&1; then
      apt-get remove -y "$pkg"
    fi
  done
  install -m 0755 -d /etc/apt/keyrings
  curl -fsSL https://download.docker.com/linux/ubuntu/gpg -o /etc/apt/keyrings/docker.asc
  chmod a+r /etc/apt/keyrings/docker.asc
  echo "deb [arch=$(dpkg --print-architecture) signed-by=/etc/apt/keyrings/docker.asc] https://download.docker.com/linux/ubuntu ${CODENAME} stable" \
    > /etc/apt/sources.list.d/docker.list
  apt-get update -y
  apt-get install -y docker-ce docker-ce-cli containerd.io docker-buildx-plugin docker-compose-plugin
fi
systemctl enable --now containerd docker
docker --version
docker compose version

step "docker group"
if [[ -n ${TARGET_USER} && ${TARGET_USER} != root ]]; then
  if id -nG "${TARGET_USER}" | tr ' ' '\n' | grep -qx docker; then
    echo "${TARGET_USER} is already in the docker group"
  else
    usermod -aG docker "${TARGET_USER}"
    echo "Added ${TARGET_USER} to the docker group: log out and back in (or run: newgrp docker)"
  fi
else
  warn "no sudo user found; to use docker without sudo run: sudo usermod -aG docker <your-user>"
fi

step "Swap (needed for the Rust build when RAM is under 3 GB)"
mem_kb=$(awk '/^MemTotal:/ {print $2}' /proc/meminfo)
echo "RAM: $((mem_kb / 1024)) MB"
if (( mem_kb >= 3 * 1024 * 1024 )); then
  echo "Enough RAM, no swapfile needed"
elif swapon --show=NAME --noheadings | grep -qx /swapfile; then
  echo "/swapfile is already on"
else
  if [[ ! -f /swapfile ]]; then
    fallocate -l 2G /swapfile || dd if=/dev/zero of=/swapfile bs=1M count=2048 status=none
    chmod 600 /swapfile
    mkswap /swapfile
  fi
  swapon /swapfile
  echo "/swapfile is on"
fi
if [[ -f /swapfile ]]; then
  grep -q '^/swapfile ' /etc/fstab || echo '/swapfile none swap sw 0 0' >> /etc/fstab
  # Use swap only under real memory pressure (the build), not for the running game.
  echo 'vm.swappiness=10' > /etc/sysctl.d/99-zhi-wedding-swap.conf
  sysctl -q -p /etc/sysctl.d/99-zhi-wedding-swap.conf
fi
free -h

step "Clock"
# Game times are RFC 3339 with +05:30, so the timezone setting doesn't matter (UTC is fine), but the
# clock itself must be right: the server times every play. EC2 syncs it through chrony.
timedatectl status | sed -n '1,8p' || true
synced=$(timedatectl show -p NTPSynchronized --value 2>/dev/null || echo unknown)
if [[ ${synced} == yes ]]; then
  echo "Clock is synchronised"
else
  warn "clock not synchronised yet (NTPSynchronized=${synced}). Check: timedatectl; chronyc tracking"
fi
if command -v chronyc >/dev/null 2>&1; then
  chronyc tracking | grep -E '^(Reference ID|System time|Leap status)' || true
fi

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
step "Done. Next steps"
cat <<EOF
  1. Log out and back in, so "${TARGET_USER:-your user}" can run docker without sudo.
  2. cd ${here}
  3. cp .env.example .env && chmod 600 .env
  4. Edit .env: API_DOMAIN, ADMIN_KEY (openssl rand -hex 24), ALLOWED_ORIGINS.
  5. docker compose up -d --build        (the first build takes several minutes)
  6. docker compose ps                   (api healthy, caddy and backup running)
  7. curl https://<API_DOMAIN>/api/wedding/health   -> {"ok":true}
EOF
