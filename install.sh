#!/usr/bin/env bash
# Installation d'imonitor sur la machine locale (à exécuter en root :
#   sudo ./install.sh).
#
# - compile le binaire release et l'installe dans /usr/local/bin
# - crée l'utilisateur système imonitor (sysusers.d)
# - installe la règle udev RAPL (lecture puissance CPU, groupe imonitor)
# - installe et active l'unité systemd (daemon sans root)
# - ajoute l'utilisateur appelant au groupe imonitor (lecture de la base)
set -euo pipefail
cd "$(dirname "$0")"

if [[ $EUID -ne 0 ]]; then
  echo "erreur : lance en root : sudo ./install.sh" >&2
  exit 1
fi
SUDO_USER="${SUDO_USER:-root}"

echo "== build release =="
cargo build --release --workspace

echo "== binaire =="
install -m755 target/release/imonitor /usr/local/bin/imonitor

echo "== utilisateur système =="
install -Dm644 systemd/sysusers.d/imonitor.conf /etc/sysusers.d/imonitor.conf
systemd-sysusers /etc/sysusers.d/imonitor.conf

echo "== udev : RAPL lisible par le groupe imonitor =="
install -Dm644 systemd/69-imonitor-powercap.rules /etc/udev/rules.d/69-imonitor-powercap.rules
chgrp -R imonitor /sys/class/powercap/ && chmod -R g+rX /sys/class/powercap/
udevadm trigger --subsystem-match=powercap --action=add || true

echo "== service systemd =="
install -Dm644 systemd/imonitor.service /etc/systemd/system/imonitor.service
systemctl daemon-reload
systemctl enable --now imonitor

echo "== accès à la base pour $SUDO_USER =="
usermod -aG imonitor "$SUDO_USER"

echo
echo "terminé. état du service :"
systemctl --no-pager -l status imonitor | head -5
echo
echo "la commande imonitor status sera accessible à $SUDO_USER après reconnexion (groupe imonitor)."
