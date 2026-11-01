# imonitor

Surveillance thermique longue durée pour Linux. Le but : détecter **quand il
est temps d'entretenir la machine** — dépoussiérer, refaire la pâte thermique
du CPU ou de la carte graphique — en s'appuyant sur des mesures plutôt que
sur un calendrier arbitraire.

## Le principe

La dégradation du refroidissement (poussière, pâte sèche) est lente : +1 à
3 °C par an à charge égale, invisible à l'œil nu. imonitor enregistre en
permanence températures, ventilateurs, puissances et charge, puis compare
**les mêmes situations** (même puissance consommée, même saison) sur des
mois et des années.

Deux indicateurs complémentaires :

- **Température à puissance égale** qui monte → pâte thermique ou contact
  radiateur.
- **RPM à charge égale** qui monte → poussière (le ventilateur compense).

## Architecture

- `imonitor-core` : collecte sysfs (hwmon, RAPL, loadavg), stockage SQLite
  à paliers, analyse.
- `imonitor-cli` : binaire `imonitor` — daemon géré par systemd, plus les
  sous-commandes de consultation.

```
imonitor daemon    # collecte (30 s par défaut) — lancé par systemd
imonitor status    # dernières valeurs + état de la base
imonitor sensors   # capteurs découverts
imonitor checkup   # test de charge standardisé (avant/après entretien)
imonitor report    # dérive mois vs mois, à charge égale
imonitor alert     # seuils de dérive (exit 2 si alerte) — timer hebdo fourni
imonitor serve     # interface web locale : http://127.0.0.1:8642
imonitor compact   # compactage manuel (sinon quotidien, automatique)
```

## Stockage : compression logique à paliers

| Palier | Données | Rétention | Coût |
|---|---|---|---|
| 0 | Brut à la résolution de collecte | 30 jours | ~15 Mo constants |
| 1 | Agrégats horaires (min/avg/max) | indéfini | ~4 Mo/an |
| 2 | Stats mensuelles bucketisées par tranche de puissance | pour toujours | ~0,3 Mo/an |

La purge du palier 0 rend l'espace au disque (`auto_vacuum INCREMENTAL`),
et le daemon affiche sa propre volumétrie.

## Installation (sans root pour le daemon)

Le plus simple :

```sh
sudo ./install.sh
```

Le script compile le binaire release, l'installe dans `/usr/local/bin`, crée
l'utilisateur système `imonitor`, installe la règle udev RAPL, active le
service, et ajoute ton utilisateur au groupe `imonitor` (accès à la base).
Lis le script avant de l'exécuter — il modifie le système.

Installation manuelle équivalente :

```sh
cargo install --path crates/imonitor-cli   # installe le binaire

# utilisateur système du daemon (créé par systemd-sysusers)
sudo install -Dm644 systemd/sysusers.d/imonitor.conf /etc/sysusers.d/imonitor.conf
sudo systemd-sysusers /etc/sysusers.d/imonitor.conf

# lecture RAPL pour le groupe imonitor (optionnel, voir l'avertissement
# dans le fichier de règle ; sans elle : dégradation propre)
sudo install -Dm644 systemd/69-imonitor-powercap.rules /etc/udev/rules.d/69-imonitor-powercap.rules
sudo udevadm trigger --subsystem-match=powercap

sudo install -Dm644 systemd/imonitor.service /etc/systemd/system/imonitor.service
sudo systemctl daemon-reload
sudo systemctl enable --now imonitor

# pour consulter la base avec ton propre utilisateur :
sudo usermod -aG imonitor $USER   # puis reconnexion
```

## Configuration (rôles personnalisés, capteurs ignorés)

Le collector devine les rôles automatiquement, mais pas tout : sur un
Super-IO (nct6798...), les ventilateurs n'ont pas de libellé (« fan 6 »
peut être une pomme d'AIO ou un ventilateur boîtier), et certaines broches
thermiques sont non connectées (valeurs aberrantes).

Fichier `/etc/imonitor.toml` (ou `~/.config/imonitor/imonitor.toml`) :

```toml
[[sensor]]
chip = "nct6798"
label = "6"            # le fan 6 : la pompe de l'AIO
role = "pump"

[[sensor]]
chip = "nct6798"
label = "AUXTIN2"      # broche non connectée : -62°C de bruit
ignore = true
```

Un exemple complet pour ASUS ROG STRIX B550-F + AIO est fourni dans
`docs/imonitor.toml.exemple`. Pour le daemon système, seul
`/etc/imonitor.toml` est accessible. Vérification : `imonitor sensors`.

## Mesure de la puissance CPU

Deux sources selon le matériel :

- **RAPL** (`/sys/class/powercap`), via la règle udev fournie : précis,
  mais fichier verrouillé par défaut (canal auxiliaire de consommation).
  Sur les systèmes **SELinux enforcing** (Fedora...), la modification des
  permissions sysfs peut être refusée ou réinitialisée : dans ce cas le
  daemon fonctionne en mode dégradé, sans puissance CPU — la normalisation
  CPU se fait alors par la charge (loadavg).
- **Dégradation assumée** : sans RAPL, imonitor collecte quand même
  températures, ventilateurs et charge. La puissance GPU (amdgpu) est,
  elle, toujours lisible.

## Protocole de baseline (machine jamais entretenue)

Une machine de 5 ans n'a plus de point de référence sain. Le protocole :

1. Laisser collecter quelques semaines (état actuel).
2. Nettoyer la poussière → mesurer.
3. Repaste CPU/GPU → mesurer : **ce point devient la baseline saine**.
4. Ensuite, le `report` (à venir) surveille la dérive depuis ce point.

## Feuille de route

- [x] `report` : comparaison du dernier mois complet au même mois l'an
      dernier, à charge égale (palier 2 bucketisé). Sans 12 mois de recul :
      repli sur le mois précédent, signalé « HORS SAISON ».
- [x] Alertes scriptables : `imonitor alert [--threshold N]`, exit code 2
      au-delà du seuil (5 °C / 300 RPM par défaut), fenêtres de même saison
      uniquement. Timer hebdomadaire fourni (`imonitor-alert.timer`,
      installé par `install.sh` ; exit 2 = service « failed » dans le
      journal, c'est le signal).
- [x] `checkup` : test de charge standardisé. Burn CPU intégré (toutes
      threads) ou charge externe via `--cmd` (ex. bench GPU). Échantillonnage
      fin, plateau (dernière minute) enregistré dans une table dédiée,
      comparaison automatique avec le checkup précédent du même type.
      Pour la base du service : `sudo -u imonitor imonitor checkup ...`.
- [x] `serve` : interface web locale, lecture seule, 127.0.0.1 uniquement,
      zéro framework (HTTP minimal + page embarquée).
      `http://127.0.0.1:8642` — état temps réel, rapport de dérive,
      checkups. Unité systemd fournie (`imonitor-serve.service`).
- [x] Événements de throttling : détectés a posteriori via le rapport
      (temp ≥ criticité) et les max des paliers 1/2.
- [ ] Burn GPU intégré (compute Vulkan) — en attendant, `--cmd` avec un
      bench externe ou la collecte passive pendant une session de jeu
      (la bucketisation PPT normalise à charge égale).
- [ ] Backend DuckDB en lecture (via `sqlite_scanner`) — seulement si
      l'analyse l'exige un jour.

## Développement

```sh
cargo build --workspace
cargo test --workspace
cargo run --bin imonitor -- sensors
cargo run --bin imonitor -- daemon --db /tmp/imonitor-test.db --interval 10
```
