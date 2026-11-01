//! Configuration optionnelle (TOML) : rôles personnalisés et capteurs
//! ignorés.
//!
//! Le collector découvre automatiquement les capteurs et devine la plupart
//! des rôles, mais il ne peut pas tout savoir : sur un Super-IO (nct6798...),
//! les ventilateurs n'ont pas de libellé (« fan 6 » est la pompe d'un AIO
//! sur telle machine, un boîtier sur une autre), et certaines broches
//! thermiques sont non connectées (valeurs aberrantes type AUXTIN -62°C).
//!
//! Le fichier permet de corriger cela :
//!
//! ```toml
//! # /etc/imonitor.toml
//! [[sensor]]
//! chip = "nct6798"
//! label = "6"
//! role = "pump"
//!
//! [[sensor]]
//! chip = "nct6798"
//! label = "AUXTIN2"
//! ignore = true
//! ```
//!
//! Chemins recherchés par défaut : `/etc/imonitor.toml`, puis
//! `$HOME/.config/imonitor/imonitor.toml`. Pour le daemon système, seul
//! `/etc/imonitor.toml` est accessible (ProtectHome).

use crate::collector::SensorDef;
use serde::Deserialize;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub sensor: Vec<SensorOverride>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SensorOverride {
    pub chip: String,
    pub label: String,
    pub role: Option<String>,
    #[serde(default)]
    pub ignore: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("toml: {0}")]
    Toml(#[from] toml::de::Error),
}

impl Config {
    /// Charge un fichier de configuration explicite (erreur fatale si
    /// illisible : mieux vaut ne pas surveiller à moitié en silence).
    pub fn load(path: &Path) -> Result<Config, Error> {
        let content = fs::read_to_string(path)?;
        Ok(toml::from_str(&content)?)
    }

    /// Charge le premier fichier de configuration existant parmi les
    /// emplacements par défaut ; configuration vide si aucun.
    pub fn discover_default() -> Config {
        let mut candidates: Vec<std::path::PathBuf> = vec!["/etc/imonitor.toml".into()];
        if let Ok(home) = std::env::var("HOME") {
            candidates.push([&home, ".config", "imonitor", "imonitor.toml"].iter().collect());
        }
        for path in candidates {
            if path.is_file() {
                return Self::load(&path).unwrap_or_else(|e| {
                    eprintln!("avertissement : config {path:?} ignorée : {e}");
                    Config::default()
                });
            }
        }
        Config::default()
    }

    /// Applique les overrides aux définitions découvertes : renvoie le
    /// nombre de modifications (rôles remplacés + capteurs retirés).
    pub fn apply(&self, defs: &mut Vec<SensorDef>) -> usize {
        let mut changed = 0;
        let mut i = 0;
        while i < defs.len() {
            if let Some(o) = self.find(&defs[i]) {
                if o.ignore {
                    defs.remove(i);
                    changed += 1;
                    continue;
                }
                if let Some(role) = &o.role {
                    if defs[i].role.as_deref() != Some(role.as_str()) {
                        defs[i].role = Some(role.clone());
                        changed += 1;
                    }
                }
            }
            i += 1;
        }
        changed
    }

    fn find(&self, d: &SensorDef) -> Option<&SensorOverride> {
        self.sensor
            .iter()
            .find(|o| o.chip == d.chip && o.label == d.label)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collector::Kind;
    use std::path::PathBuf;

    fn def(chip: &str, label: &str, role: Option<&str>) -> SensorDef {
        SensorDef {
            chip: chip.into(),
            unit: "u".into(),
            label: label.into(),
            kind: Kind::Fan,
            role: role.map(String::from),
            path: PathBuf::from("/dev/null"),
        }
    }

    fn cfg(toml: &str) -> Config {
        toml::from_str(toml).unwrap()
    }

    #[test]
    fn override_role_et_ignore() {
        let c = cfg(
            r#"
[[sensor]]
chip = "nct6798"
label = "6"
role = "pump"

[[sensor]]
chip = "nct6798"
label = "AUXTIN2"
ignore = true
"#,
        );
        let mut defs = vec![
            def("nct6798", "6", None),
            def("nct6798", "AUXTIN2", None),
            def("k10temp", "Tctl", Some("cpu_tctl")),
        ];
        let n = c.apply(&mut defs);
        assert_eq!(n, 2);
        assert_eq!(defs.len(), 2);
        assert_eq!(defs[0].role.as_deref(), Some("pump"));
        assert_eq!(defs[1].chip, "k10temp");
    }

    #[test]
    fn config_vide_ne_change_rien() {
        let c = Config::default();
        let mut defs = vec![def("nct6798", "6", Some("cpu_fan"))];
        assert_eq!(c.apply(&mut defs), 0);
        assert_eq!(defs.len(), 1);
    }
}
