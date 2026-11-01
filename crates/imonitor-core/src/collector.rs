//! Découverte et lecture des capteurs via sysfs.
//!
//! Sources :
//! - `/sys/class/hwmon` : températures (k10temp, coretemp, amdgpu, nvme...),
//!   ventilateurs et puissance GPU (amdgpu expose `power1_average` en µW).
//! - `/sys/class/powercap/intel-rapl:0/energy_uj` : énergie cumulée du CPU
//!   (nécessite root), convertie en watts par delta entre deux échantillons.
//! - `/proc/loadavg` : charge système, normalisateur de secours quand RAPL
//!   n'est pas lisible.
//!
//! Les capteurs sont découverts au démarrage du daemon et identifiés par un
//! identifiant stable (le lien `device` du hwmon, pas l'index `hwmonN` qui
//! peut changer d'un boot à l'autre).

use serde::Serialize;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Type physique de la mesure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Temp,
    Fan,
    Power,
    Load,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Temp => "temp",
            Kind::Fan => "fan",
            Kind::Power => "power",
            Kind::Load => "load",
        }
    }

    pub fn from_str(s: &str) -> Option<Kind> {
        match s {
            "temp" => Some(Kind::Temp),
            "fan" => Some(Kind::Fan),
            "power" => Some(Kind::Power),
            "load" => Some(Kind::Load),
            _ => None,
        }
    }

    /// Unité d'affichage.
    pub fn unit_label(self) -> &'static str {
        match self {
            Kind::Temp => "°C",
            Kind::Fan => "RPM",
            Kind::Power => "W",
            Kind::Load => "",
        }
    }
}

/// Un capteur découvert au démarrage.
#[derive(Debug, Clone, Serialize)]
pub struct SensorDef {
    /// Chipset sysfs (`k10temp`, `amdgpu`, `nvme`, `rapl`, `proc`).
    pub chip: String,
    /// Identifiant stable du périphérique, dérivé du lien `device` du hwmon.
    pub unit: String,
    /// Label lisible (`Tctl`, `edge`, `Composite`...) ou index du fichier.
    pub label: String,
    pub kind: Kind,
    /// Rôle logique pour l'analyse (`cpu_tctl`, `gpu_edge`...), si reconnu,
    /// ou défini via le fichier de configuration.
    pub role: Option<String>,
    /// Chemin sysfs brut à lire.
    #[serde(skip)]
    pub path: PathBuf,
}

/// Une lecture horodatée : index du capteur dans le `Collector`, valeur SI.
#[derive(Debug, Clone)]
pub struct Reading {
    pub idx: usize,
    pub value: f64,
}

/// Collecte les capteurs de la machine.
pub struct Collector {
    defs: Vec<SensorDef>,
    rapl_idx: Option<usize>,
    /// Dernière lecture (énergie µJ, ts) pour le calcul de puissance RAPL.
    rapl_last: Option<(f64, i64)>,
}

impl Collector {
    /// Découvre les capteurs disponibles. Ne renvoie jamais une erreur
    /// matérielle : ce qui est illisible est simplement absent.
    pub fn discover() -> io::Result<Self> {
        let mut defs: Vec<SensorDef> = Vec::new();

        for entry in fs::read_dir("/sys/class/hwmon")? {
            let hwm = entry?.path();
            let name = read_trim(&hwm.join("name")).unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            let unit = stable_unit(&hwm, &name);
            match name.as_str() {
                "k10temp" | "zenpower" | "coretemp" => {
                    for (idx, path, label) in enumerate_inputs(&hwm, "temp", "_input") {
                        let role = temp_role(&name, &label).map(|r| r.to_string());
                        defs.push(SensorDef {
                            chip: name.clone(),
                            unit: unit.clone(),
                            label,
                            kind: Kind::Temp,
                            role,
                            path,
                        });
                        let _ = idx;
                    }
                }
                "amdgpu" | "radeon" | "nouveau" => {
                    for (_idx, path, label) in enumerate_inputs(&hwm, "temp", "_input") {
                        let role = temp_role(&name, &label).map(|r| r.to_string());
                        defs.push(SensorDef {
                            chip: name.clone(),
                            unit: unit.clone(),
                            label,
                            kind: Kind::Temp,
                            role,
                            path,
                        });
                    }
                    for (_idx, path, label) in enumerate_inputs(&hwm, "power", "_average") {
                        defs.push(SensorDef {
                            chip: name.clone(),
                            unit: unit.clone(),
                            label,
                            kind: Kind::Power,
                            role: Some("gpu_power".into()),
                            path,
                        });
                    }
                    for (idx, path, label) in enumerate_inputs(&hwm, "fan", "_input") {
                        // Les fans amdgpu n'ont pas de `_label` : le premier
                        // fan (index 1) reçoit le rôle `gpu_fan`.
                        let role = (idx == "1").then(|| "gpu_fan".to_string());
                        defs.push(SensorDef {
                            chip: name.clone(),
                            unit: unit.clone(),
                            label,
                            kind: Kind::Fan,
                            role,
                            path,
                        });
                    }
                }
                "nvme" => {
                    for (_idx, path, label) in enumerate_inputs(&hwm, "temp", "_input") {
                        defs.push(SensorDef {
                            chip: name.clone(),
                            unit: unit.clone(),
                            label,
                            kind: Kind::Temp,
                            role: Some("nvme_temp".into()),
                            path,
                        });
                    }
                }
                _ => {
                    // Chips génériques (asusec, nct6775, acpitz...) :
                    // températures et ventilateurs avec rôles par libellé.
                    // Sauter les capteurs sans intérêt thermique.
                    if name.starts_with("iwlwifi") || name.starts_with("hidpp") {
                        continue;
                    }
                    for (_idx, path, label) in enumerate_inputs(&hwm, "temp", "_input") {
                        let role = generic_temp_role(&label).map(|r| r.to_string());
                        defs.push(SensorDef {
                            chip: name.clone(),
                            unit: unit.clone(),
                            label,
                            kind: Kind::Temp,
                            role,
                            path,
                        });
                    }
                    for (_idx, path, label) in enumerate_inputs(&hwm, "fan", "_input") {
                        let role = generic_fan_role(&label).map(|r| r.to_string());
                        defs.push(SensorDef {
                            chip: name.clone(),
                            unit: unit.clone(),
                            label,
                            kind: Kind::Fan,
                            role,
                            path,
                        });
                    }
                }
            }
        }

        // Charge système (normalisateur universel, toujours lisible).
        defs.push(SensorDef {
            chip: "proc".into(),
            unit: "proc".into(),
            label: "load1".into(),
            kind: Kind::Load,
            role: Some("load1".into()),
            path: PathBuf::from("/proc/loadavg"),
        });

        // Puissance CPU via RAPL (lecture root uniquement).
        let rapl_idx = discover_rapl().map(|path| {
            defs.push(SensorDef {
                chip: "rapl".into(),
                unit: "intel-rapl:0".into(),
                label: "package-0".into(),
                kind: Kind::Power,
                role: Some("cpu_power".into()),
                path,
            });
            defs.len() - 1
        });

        Ok(Collector {
            defs,
            rapl_idx,
            rapl_last: None,
        })
    }

    pub fn defs(&self) -> &[SensorDef] {
        &self.defs
    }

    /// Applique les overrides du fichier de configuration (rôles
    /// personnalisés, capteurs ignorés), puis recalcule l'index RAPL.
    pub fn apply_overrides(&mut self, cfg: &crate::config::Config) -> usize {
        let n = cfg.apply(&mut self.defs);
        self.rapl_idx = self.defs.iter().position(|d| d.chip == "rapl");
        n
    }

    /// Lit tous les capteurs. Renvoie les valeurs converties en unités SI
    /// (°C, RPM, W, charge) et les erreurs de lecture individuelles.
    pub fn read_all(&mut self, ts: i64) -> (Vec<Reading>, Vec<String>) {
        let mut readings = Vec::new();
        let mut errors = Vec::new();

        for (i, def) in self.defs.iter().enumerate() {
            if Some(i) == self.rapl_idx {
                match read_trim(&def.path) {
                    Ok(raw) => {
                        let uj: f64 = raw.parse().unwrap_or(0.0);
                        if let Some((last_uj, last_ts)) = self.rapl_last {
                            let dt = ts - last_ts;
                            if dt > 0 && uj >= last_uj {
                                let watts = (uj - last_uj) / dt as f64 / 1_000_000.0;
                                readings.push(Reading {
                                    idx: i,
                                    value: watts,
                                });
                            }
                        }
                        self.rapl_last = Some((uj, ts));
                    }
                    Err(_) => {
                        self.rapl_last = None;
                    }
                }
            } else {
                match read_value(def) {
                    Ok(v) => readings.push(Reading { idx: i, value: v }),
                    Err(e) => errors.push(format!("{} {}: {}", def.chip, def.label, e)),
                }
            }
        }

        (readings, errors)
    }
}

/// Lit une valeur et la convertit en unité SI selon le type.
pub fn read_value(def: &SensorDef) -> io::Result<f64> {
    let raw = read_trim(&def.path)?;
    let parse = |s: &str| {
        s.parse::<f64>()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    };
    match def.kind {
        Kind::Load => {
            let first = raw
                .split_whitespace()
                .next()
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "loadavg vide"))?;
            parse(first)
        }
        Kind::Temp => Ok(parse(&raw)? / 1000.0),
        Kind::Fan => parse(&raw),
        // hwmon expose les puissances en µW.
        Kind::Power => Ok(parse(&raw)? / 1_000_000.0),
    }
}

fn read_trim(path: &Path) -> io::Result<String> {
    Ok(fs::read_to_string(path)?.trim().to_string())
}

/// Identifiant stable du périphérique : le basename du lien `device`
/// (ex. `nvme0`, `0000:0a:00.0`), en repli le basename du hwmon.
fn stable_unit(hwm: &Path, name: &str) -> String {
    hwm.join("device")
        .read_link()
        .ok()
        .and_then(|p| p.file_name().map(|s| s.to_string_lossy().into_owned()))
        .or_else(|| hwm.file_name().map(|s| s.to_string_lossy().into_owned()))
        .unwrap_or_else(|| name.to_string())
}

/// Énumère les fichiers `prefixNsuffix` d'un hwmon, avec leur label résolu
/// (`prefixN_label` si présent, sinon l'index N).
fn enumerate_inputs(dir: &Path, prefix: &str, suffix: &str) -> Vec<(String, PathBuf, String)> {
    let mut found: Vec<(u32, String, PathBuf, String)> = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    for entry in entries.flatten() {
        let fname = entry.file_name().to_string_lossy().into_owned();
        let Some(rest) = fname.strip_prefix(prefix) else {
            continue;
        };
        let Some(idx) = rest.strip_suffix(suffix) else {
            continue;
        };
        if idx.is_empty() || !idx.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let label = fs::read_to_string(
            entry
                .path()
                .with_file_name(format!("{prefix}{idx}_label")),
        )
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| idx.to_string());
        found.push((idx.parse().unwrap_or(0), idx.to_string(), entry.path(), label));
    }
    found.sort_by_key(|(n, _, _, _)| *n);
    found
        .into_iter()
        .map(|(_, i, p, l)| (i, p, l))
        .collect()
}

/// Attribue un rôle logique selon le chip et le label du capteur de
/// température. C'est ce rôle que l'analyse utilisera pour comparer les
/// machines entre elles.
fn temp_role(chip: &str, label: &str) -> Option<&'static str> {
    match chip {
        "k10temp" | "zenpower" => {
            if label.contains("Tctl") {
                Some("cpu_tctl")
            } else if label.contains("Tccd") {
                Some("cpu_tccd")
            } else {
                None
            }
        }
        "coretemp" => {
            if label.starts_with("Package") {
                Some("cpu_package")
            } else {
                Some("cpu_core")
            }
        }
        "amdgpu" | "radeon" | "nouveau" => {
            if label.contains("junction") {
                Some("gpu_junction")
            } else if label.contains("edge") {
                Some("gpu_edge")
            } else if label.to_lowercase().contains("mem") {
                Some("gpu_mem")
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Rôle générique pour un capteur de température de chip inconnu
/// (EC de carte mère, Super-IO), à partir de son libellé.
fn generic_temp_role(label: &str) -> Option<&'static str> {
    let l = label.to_lowercase();
    if l.contains("cpu") {
        Some("board_cpu_temp")
    } else if l.contains("chipset") {
        Some("chipset_temp")
    } else if l.contains("vrm") {
        Some("vrm_temp")
    } else if l.contains("board") || l.contains("system") || l.contains("sys") {
        Some("board_temp")
    } else {
        None
    }
}

/// Rôle générique pour un ventilateur de chip inconnu. La pompe d'un AIO
/// est le signal de santé clé — elle est testée en premier.
fn generic_fan_role(label: &str) -> Option<&'static str> {
    let l = label.to_lowercase();
    if l.contains("pump") || l.contains("aio") {
        Some("pump")
    } else if l.contains("cpu") {
        Some("cpu_fan")
    } else if l.contains("rad") {
        Some("radiator_fan")
    } else if l.contains("cha") || l.contains("chassis") || l.contains("case") || l.contains("sys")
    {
        Some("case_fan")
    } else {
        None
    }
}

/// RAPL : cumul d'énergie du package CPU, lisible uniquement par root.
/// Renvoie le chemin si accessible.
fn discover_rapl() -> Option<PathBuf> {
    let path = PathBuf::from("/sys/class/powercap/intel-rapl:0/energy_uj");
    fs::read_to_string(&path).ok().map(|_| path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_k10temp() {
        assert_eq!(temp_role("k10temp", "Tctl"), Some("cpu_tctl"));
        assert_eq!(temp_role("k10temp", "Tccd1"), Some("cpu_tccd"));
        assert_eq!(temp_role("k10temp", "temp2"), None);
    }

    #[test]
    fn roles_gpu_et_intel() {
        assert_eq!(temp_role("amdgpu", "edge"), Some("gpu_edge"));
        assert_eq!(temp_role("amdgpu", "junction"), Some("gpu_junction"));
        assert_eq!(temp_role("amdgpu", "mem MCD"), Some("gpu_mem"));
        assert_eq!(temp_role("coretemp", "Package id 0"), Some("cpu_package"));
        assert_eq!(temp_role("coretemp", "Core 0"), Some("cpu_core"));
        assert_eq!(temp_role("nvme", "Composite"), None);
    }

    #[test]
    fn roles_generiques() {
        assert_eq!(generic_temp_role("CPU"), Some("board_cpu_temp"));
        assert_eq!(generic_temp_role("Motherboard"), Some("board_temp"));
        assert_eq!(generic_temp_role("Chipset"), Some("chipset_temp"));
        assert_eq!(generic_temp_role("VRM"), Some("vrm_temp"));
        assert_eq!(generic_temp_role("Package id 0"), None);
        assert_eq!(generic_fan_role("CPU_FAN"), Some("cpu_fan"));
        assert_eq!(generic_fan_role("Pump"), Some("pump"));
        assert_eq!(generic_fan_role("AIO pump"), Some("pump"));
        assert_eq!(generic_fan_role("CHA_FAN1"), Some("case_fan"));
        assert_eq!(generic_fan_role("fan2"), None);
    }

    #[test]
    fn conversion_unites() {
        // loadavg : première colonne = charge à 1 minute.
        let l = SensorDef {
            chip: "proc".into(),
            unit: "proc".into(),
            label: "load1".into(),
            kind: Kind::Load,
            role: Some("load1".into()),
            path: PathBuf::from("/proc/loadavg"),
        };
        let v = read_value(&l).expect("loadavg doit être lisible");
        assert!(v >= 0.0);
        // Un capteur Temp pointé sur loadavg doit échouer proprement
        // (le fichier ne contient pas un nombre unique).
        let t = SensorDef {
            chip: "k10temp".into(),
            unit: "u".into(),
            label: "Tctl".into(),
            kind: Kind::Temp,
            role: None,
            path: PathBuf::from("/proc/loadavg"),
        };
        assert!(read_value(&t).is_err());
    }
}
