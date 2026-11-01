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
INVOKER_HOME="$(getent passwd "$SUDO_USER" | cut -d: -f6)"

echo "== build release =="
# cargo vient souvent de rustup, installé côté utilisateur : root ne le
# voit pas dans son PATH. On compile en tant qu'utilisateur appelant pour
# ne pas remplir target/ de fichiers appartenant à root.
if [[ -n "$SUDO_USER" && "$SUDO_USER" != "root" ]] && command -v runuser >/dev/null; then
  if ! runuser -u "$SUDO_USER" -- env PATH="$INVOKER_HOME/.cargo/bin:$PATH" cargo build --release --workspace; then
    echo "erreur : build échoué" >&2
    exit 1
  fi
else
  export PATH="$INVOKER_HOME/.cargo/bin:$PATH"
  cargo build --release --workspace
fi

echo "== binaire =="
install -m755 target/release/imonitor /usr/local/bin/imonitor

echo "== utilisateur système =="
install -Dm644 systemd/sysusers.d/imonitor.conf /etc/sysusers.d/imonitor.conf
systemd-sysusers /etc/sysusers.d/imonitor.conf

echo "== udev : RAPL lisible par le groupe imonitor (si le système l'autorise) =="
install -Dm644 systemd/69-imonitor-powercap.rules /etc/udev/rules.d/69-imonitor-powercap.rules
udevadm trigger --subsystem-match=powercap --action=add || true
if runuser -u imonitor -- test -r /sys/class/powercap/intel-rapl:0/energy_uj 2>/dev/null; then
  echo "RAPL accessible : puissance CPU collectée"
else
  echo "RAPL inaccessible (SELinux enforcing ou noyau restrictif) :"
  echo "  collecte sans puissance CPU, normalisation CPU par la charge."
  echo "  La puissance GPU reste collectée ; le reste du fonctionnement est identique."
fi

echo "== service systemd =="
install -Dm644 systemd/imonitor.service /etc/systemd/system/imonitor.service
# La config doit être lisible par le daemon (utilisateur imonitor) : un
# fichier créé par umask restrictif (0600 root) la rendrait invisible.
if [[ -f /etc/imonitor.toml ]]; then
  chmod 644 /etc/imonitor.toml
fi
systemctl daemon-reload
systemctl enable imonitor
systemctl restart imonitor

echo "== interface web locale + alerte hebdomadaire =="
install -Dm644 systemd/imonitor-serve.service /etc/systemd/system/imonitor-serve.service
install -Dm644 systemd/imonitor-alert.service /etc/systemd/system/imonitor-alert.service
install -Dm644 systemd/imonitor-alert.timer /etc/systemd/system/imonitor-alert.timer
systemctl daemon-reload
systemctl enable --now imonitor-serve
systemctl enable --now imonitor-alert.timer

echo "== accès à la base pour $SUDO_USER =="
usermod -aG imonitor "$SUDO_USER"

echo
echo "terminé. état du service :"
systemctl --no-pager -l status imonitor | head -5
echo
echo "la commande imonitor status sera accessible à $SUDO_USER après reconnexion (groupe imonitor)."
