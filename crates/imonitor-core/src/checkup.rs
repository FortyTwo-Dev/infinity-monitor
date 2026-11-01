//! Checkup : point de mesure standardisé sous charge volontaire.
//!
//! Deux modes :
//! - `cpu-burn` : charge CPU intégrée (toutes les threads, boucle de
//!   hash) — zéro dépendance, reproductible.
//! - `cmd:<commande>` : charge externe fournie par l'utilisateur (ex. bench
//!   GPU), exécutée via `sh -c`.
//!
//! Pendant le test, les capteurs sont échantillonnés finement (défaut 2 s)
//! et insérés comme échantillons ordinaires — ils enrichissent aussi les
//! paliers 1/2. Le résumé (moyenne sur le plateau = dernière minute, max,
//! valeur finale, par capteur) est stocké dans `checkups` : ce sont les
//! échantillons « dorés » du protocole avant/après entretien, jamais
//! compactés.

use crate::collector::Collector;
use crate::storage::{Result, Store};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Fenêtre du plateau thermique (fin du test) sur laquelle la moyenne est
/// calculée.
const PLATEAU_WINDOW_S: i64 = 60;

#[derive(Debug, Clone)]
pub struct CheckupConfig {
    /// `cpu-burn` ou `cmd:<commande>`.
    pub kind: String,
    /// Durée maximale du test en secondes.
    pub duration_s: u64,
    /// Intervalle d'échantillonnage en secondes.
    pub interval_s: u64,
    /// Commande de charge externe (mode cmd), exécutée via `sh -c`.
    pub cmd: Option<String>,
}

/// Stats d'un capteur pendant le checkup.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckupSensor {
    pub unit: String,
    pub chip: String,
    pub label: String,
    pub kind: String,
    pub role: Option<String>,
    /// Moyenne sur la dernière minute (plateau thermique).
    pub avg_plateau: f64,
    /// Maximum sur tout le test.
    pub max: f64,
    /// Dernière valeur.
    pub end: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckupResult {
    pub ts: i64,
    pub duration_s: u64,
    pub kind: String,
    pub sensors: Vec<CheckupSensor>,
}

fn now_ts() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// Boucle de charge CPU (hash entier, black_box pour éviter l'élision).
fn burn_thread(stop: &Arc<AtomicBool>) {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    while !stop.load(Ordering::Relaxed) {
        x = x
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        std::hint::black_box(&mut x);
    }
}

/// Exécute un checkup complet et l'enregistre. `on_sample` est appelé à
/// chaque échantillon (secondes écoulées, valeurs) pour la progression.
pub fn run(
    store: &Store,
    coll: &mut Collector,
    ids: &[i64],
    cfg: &CheckupConfig,
    on_sample: &dyn Fn(u64, &[(usize, f64)]),
) -> Result<CheckupResult> {
    let start = Instant::now();
    let ts_start = now_ts();

    // Charge : burn CPU intégré, ou commande externe.
    let mut burn_handles: Vec<thread::JoinHandle<()>> = Vec::new();
    let mut burn_stop: Option<Arc<AtomicBool>> = None;
    let mut child = None;
    if cfg.cmd.is_none() {
        let stop = Arc::new(AtomicBool::new(false));
        let threads = thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        burn_handles = (0..threads)
            .map(|_| {
                let s = Arc::clone(&stop);
                thread::spawn(move || burn_thread(&s))
            })
            .collect();
        burn_stop = Some(stop);
    } else {
        child = Some(
            Command::new("sh")
                .arg("-c")
                .arg(cfg.cmd.as_ref().unwrap())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?,
        );
    }

    // Échantillonnage.
    let mut samples: Vec<(i64, Vec<(usize, f64)>)> = Vec::new();
    'test: loop {
        let elapsed = start.elapsed().as_secs();
        if elapsed >= cfg.duration_s {
            break;
        }
        if let Some(ch) = child.as_mut() {
            if ch.try_wait()?.is_some() {
                break 'test;
            }
        }

        let ts = now_ts();
        let (readings, _errors) = coll.read_all(ts);
        let tuples: Vec<(usize, f64)> =
            readings.iter().map(|r| (r.idx, r.value)).collect();
        store.insert_sample(ts, &tuples, ids)?;
        on_sample(elapsed, &tuples);
        samples.push((ts, tuples));

        let remain = cfg.duration_s - elapsed;
        thread::sleep(Duration::from_secs(cfg.interval_s.min(remain.max(1))));
    }

    // Arrêt de la charge.
    if let Some(stop) = &burn_stop {
        stop.store(true, Ordering::Relaxed);
    }
    for handle in burn_handles {
        let _ = handle.join();
    }
    if let Some(mut ch) = child {
        let _ = ch.kill();
        let _ = ch.wait();
    }

    let duration = start.elapsed().as_secs();
    let end_ts = samples.last().map(|(ts, _)| *ts).unwrap_or(ts_start);
    let plateau_from = end_ts - PLATEAU_WINDOW_S;

    // Stats par capteur.
    let mut present: BTreeSet<usize> = BTreeSet::new();
    for (_, vals) in &samples {
        for (idx, _) in vals {
            present.insert(*idx);
        }
    }
    let defs = coll.defs();
    let mut sensors = Vec::new();
    for idx in present {
        let mut plateau: Vec<f64> = Vec::new();
        let mut all: Vec<f64> = Vec::new();
        let mut end = f64::NAN;
        for (ts, vals) in &samples {
            if let Some((_, v)) = vals.iter().find(|(i, _)| *i == idx) {
                all.push(*v);
                end = *v;
                if *ts >= plateau_from {
                    plateau.push(*v);
                }
            }
        }
        if all.is_empty() {
            continue;
        }
        let d = &defs[idx];
        sensors.push(CheckupSensor {
            unit: d.unit.clone(),
            chip: d.chip.clone(),
            label: d.label.clone(),
            kind: d.kind.as_str().to_string(),
            role: d.role.clone(),
            avg_plateau: plateau.iter().sum::<f64>() / plateau.len().max(1) as f64,
            max: all.iter().cloned().fold(f64::NEG_INFINITY, f64::max),
            end,
        });
    }

    let result = CheckupResult {
        ts: ts_start,
        duration_s: duration,
        kind: cfg.kind.clone(),
        sensors,
    };
    store.insert_checkup(
        result.ts,
        &result.kind,
        result.duration_s,
        &serde_json::to_string(&result)?,
    )?;
    Ok(result)
}

/// Checkup précédent du même type (pour la comparaison avant/après).
pub fn previous(store: &Store, kind: &str, before_ts: i64) -> Result<Option<CheckupResult>> {
    match store.last_checkup(kind, before_ts)? {
        Some((_ts, json)) => Ok(Some(serde_json::from_str(&json)?)),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collector::Kind;
    use crate::storage::Store;
    use std::path::PathBuf;

    fn tmp_db(name: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("imonitor-c-{}-{name}.db", std::process::id()));
        let _ = std::fs::remove_file(&p);
        p
    }

    fn def(unit: &str, label: &str, kind: Kind, role: Option<&str>) -> crate::collector::SensorDef {
        crate::collector::SensorDef {
            chip: "test".into(),
            unit: unit.into(),
            label: label.into(),
            kind,
            role: role.map(String::from),
            path: PathBuf::from("/dev/null"),
        }
    }

    /// Mode commande externe : le test s'arrête quand elle se termine,
    /// le résultat est enregistré et retrouvé par kind.
    #[test]
    fn checkup_mode_cmd_et_historique() {
        let db = tmp_db("cmd");
        let store = Store::open(&db).unwrap();
        let mut coll = Collector::discover().unwrap();
        let ids = store.register(coll.defs()).unwrap();

        let cfg = CheckupConfig {
            kind: "cmd:sleep 2".into(),
            duration_s: 30,
            interval_s: 1,
            cmd: Some("sleep 2".into()),
        };
        let res = run(&store, &mut coll, &ids, &cfg, &|_, _| {}).unwrap();
        assert!(res.duration_s <= 10, "s'arrête avec la commande (durée réelle {})", res.duration_s);
        assert!(
            res.sensors.iter().any(|s| s.role.as_deref() == Some("load1")),
            "la charge doit être présente dans les capteurs"
        );
        for s in &res.sensors {
            assert!(s.end.is_finite());
            assert!(s.max >= s.avg_plateau - 1e-9, "max >= plateau");
        }

        // Enregistré et retrouvable par kind, pas par un autre kind.
        assert!(previous(&store, "cmd:sleep 2", res.ts + 1).unwrap().is_some());
        assert!(previous(&store, "cmd:autre", res.ts + 1).unwrap().is_none());
    }

    /// Mode burn CPU : threads créés puis arrêtés proprement.
    #[test]
    fn burn_cpu_sarrete() {
        let stop = Arc::new(AtomicBool::new(false));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let s = stop.clone();
                thread::spawn(move || burn_thread(&s))
            })
            .collect();
        thread::sleep(Duration::from_millis(100));
        stop.store(true, Ordering::Relaxed);
        for h in handles {
            h.join().unwrap();
        }
    }
}
