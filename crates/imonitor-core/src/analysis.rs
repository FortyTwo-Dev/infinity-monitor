//! Analyse : palier 2 et rapport de dérive.
//!
//! Le palier 2 agrège le brut (avant purge) en stats mensuelles
//! *bucketisées par tranche du normalisateur* (puissance CPU/GPU, ou charge
//! en dégradation). C'est la compression logique « orientée requête » :
//! quelques centaines de Ko par an, mais la structure temp↔puissance est
//! préservée, donc le rapport peut comparer « à charge égale ».
//!
//! Le rapport compare le dernier mois complet au même mois de l'année
//! précédente (même saison). Sans 12 mois de recul, il retombe sur le mois
//! précédent et le signale explicitement.

use crate::collector::Kind;
use crate::storage::{Result, Store};
use rusqlite::params;
use serde::Serialize;
use std::collections::HashMap;

/// Bornes des tranches de puissance (W). Le bucket i couvre
/// [EDGES[i], EDGES[i+1]) ; le dernier couvre [EDGES[last], +inf).
pub const POWER_EDGES: &[f64] = &[0.0, 5.0, 15.0, 30.0, 50.0, 75.0, 100.0, 150.0];
/// Bornes des tranches de charge (load1), normalisateur de secours.
pub const LOAD_EDGES: &[f64] = &[0.0, 0.25, 0.5, 1.0, 2.0, 4.0, 8.0, 16.0];

/// Nombre minimal d'échantillons par fenêtre pour qu'une ligne du rapport
/// soit affichée.
pub const MIN_N: i64 = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NormKind {
    Power,
    Load,
}

impl NormKind {
    pub fn edges(self) -> &'static [f64] {
        match self {
            NormKind::Power => POWER_EDGES,
            NormKind::Load => LOAD_EDGES,
        }
    }

    pub fn unit(self) -> &'static str {
        match self {
            NormKind::Power => "W",
            NormKind::Load => "",
        }
    }
}

/// Indice de tranche pour une valeur du normalisateur.
pub fn bucket_index(edges: &[f64], v: f64) -> usize {
    for (i, e) in edges.iter().enumerate() {
        if v < *e {
            return i.saturating_sub(1);
        }
    }
    edges.len().saturating_sub(1)
}

/// Libellé lisible d'une tranche ("<5 W", "5-15 W", ">=150 W").
pub fn bucket_label(edges: &[f64], unit: &str, i: usize) -> String {
    let fmt = |v: f64| {
        if (v - v.round()).abs() < 1e-9 {
            format!("{}", v.round() as i64)
        } else {
            format!("{v}")
        }
    };
    let last = edges.len().saturating_sub(1);
    if i == 0 {
        format!("<{} {}", fmt(edges[1]), unit).trim_end().into()
    } else if i == last {
        format!(">={} {}", fmt(edges[last]), unit).trim_end().into()
    } else {
        format!("{}-{} {}", fmt(edges[i]), fmt(edges[i + 1]), unit)
            .trim_end()
            .into()
    }
}

/// Référence à un capteur enregistré.
#[derive(Debug, Clone, Serialize)]
pub struct SensorRef {
    pub id: i64,
    pub chip: String,
    pub label: String,
    pub kind: String,
}

/// Paire (capteur mesuré, normalisateur) exploitée par le rapport.
#[derive(Debug, Clone)]
pub struct Pair {
    pub target: SensorRef,
    pub norm: SensorRef,
    pub norm_kind: NormKind,
}

fn by_role(store: &Store, role: &str) -> Result<Option<SensorRef>> {
    let mut stmt = store.conn.prepare(
        "SELECT id, chip, label, kind FROM sensors WHERE role = ?1 ORDER BY id LIMIT 1",
    )?;
    let mut rows = stmt.query(params![role])?;
    Ok(match rows.next()? {
        Some(r) => Some(SensorRef {
            id: r.get(0)?,
            chip: r.get(1)?,
            label: r.get(2)?,
            kind: r.get(3)?,
        }),
        None => None,
    })
}

/// Paires présentes sur cette machine. GPU : chaque capteur amdgpu
/// normalisé par la puissance GPU. CPU : par RAPL si disponible, sinon par
/// la charge (dégradation sans root ni règle udev).
pub fn pairs(store: &Store) -> Result<Vec<Pair>> {
    let mut out = Vec::new();

    if let Some(norm) = by_role(store, "gpu_power")? {
        for role in ["gpu_junction", "gpu_edge", "gpu_mem", "gpu_fan"] {
            if let Some(target) = by_role(store, role)? {
                out.push(Pair {
                    target,
                    norm: norm.clone(),
                    norm_kind: NormKind::Power,
                });
            }
        }
    }

    let cpu_norm = match by_role(store, "cpu_power")? {
        Some(s) => Some((s, NormKind::Power)),
        None => by_role(store, "load1")?.map(|s| (s, NormKind::Load)),
    };
    if let Some((norm, norm_kind)) = &cpu_norm {
        for role in ["cpu_tctl", "cpu_tccd", "cpu_package"] {
            if let Some(target) = by_role(store, role)? {
                out.push(Pair {
                    target,
                    norm: norm.clone(),
                    norm_kind: *norm_kind,
                });
            }
        }
    }

    Ok(out)
}

/// Palier 2 : traite le brut de la fenêtre [watermark, cutoff) avant qu'il
/// ne soit purgé. Le watermark `monthly_done_until` garantit qu'aucun
/// échantillon n'est compté deux fois.
pub fn update_monthly(store: &Store, cutoff: i64) -> Result<usize> {
    let done = store
        .get_meta("monthly_done_until")?
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(0);
    if cutoff <= done {
        return Ok(0);
    }

    let pairs = pairs(store)?;
    let mut written = 0;

    for p in &pairs {
        let edges = p.norm_kind.edges();
        let mut acc: HashMap<(i64, usize), (f64, f64, i64)> = HashMap::new();

        let mut stmt = store.conn.prepare(
            "SELECT t.ts, t.value, n.value
             FROM samples t
             JOIN samples n ON n.ts = t.ts AND n.sensor_id = ?1
             WHERE t.sensor_id = ?2 AND t.ts >= ?3 AND t.ts < ?4",
        )?;
        let mut rows = stmt.query(params![p.norm.id, p.target.id, done, cutoff])?;
        while let Some(r) = rows.next()? {
            let ts: i64 = r.get(0)?;
            let tv: f64 = r.get(1)?;
            let nv: f64 = r.get(2)?;
            let e = acc
                .entry((month_index(ts), bucket_index(edges, nv)))
                .or_insert((0.0, f64::NEG_INFINITY, 0));
            e.0 += tv;
            e.1 = e.1.max(tv);
            e.2 += 1;
        }

        for ((month, bucket), (vsum, vmax, n)) in acc {
            store.conn.execute(
                "INSERT INTO monthly (sensor_id, norm_id, month, bucket, vsum, vmax, n)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT (sensor_id, norm_id, month, bucket) DO UPDATE SET
                    vsum = monthly.vsum + excluded.vsum,
                    vmax = MAX(monthly.vmax, excluded.vmax),
                    n = monthly.n + excluded.n",
                params![p.target.id, p.norm.id, month, bucket, vsum, vmax, n],
            )?;
            written += 1;
        }
    }

    store.set_meta("monthly_done_until", &cutoff.to_string())?;
    Ok(written)
}

/// Une ligne du rapport : une tranche de charge comparée entre deux mois.
#[derive(Debug, Clone, Serialize)]
pub struct ReportRow {
    pub label: String,
    pub avg_b: f64,
    pub avg_a: f64,
    pub delta: f64,
    pub n_b: i64,
    pub n_a: i64,
}

/// Rapport d'une paire de capteurs entre deux fenêtres mensuelles.
#[derive(Debug, Clone, Serialize)]
pub struct PairReport {
    pub target_role: String,
    pub target_label: String,
    pub target_chip: String,
    pub target_unit: String,
    pub norm_label: String,
    pub norm_unit: String,
    pub month_a: String,
    pub month_b: String,
    pub season_safe: bool,
    pub rows: Vec<ReportRow>,
}

fn month_stats(
    store: &Store,
    target_id: i64,
    norm_id: i64,
    month: i64,
) -> Result<Vec<(usize, f64, i64)>> {
    let mut stmt = store.conn.prepare(
        "SELECT bucket, vsum, n FROM monthly
         WHERE sensor_id = ?1 AND norm_id = ?2 AND month = ?3 AND n > 0",
    )?;
    let mut rows = stmt.query(params![target_id, norm_id, month])?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let bucket: usize = r.get(0)?;
        let vsum: f64 = r.get(1)?;
        let n: i64 = r.get(2)?;
        out.push((bucket, vsum, n));
    }
    Ok(out)
}

/// Rapport de dérive : dernier mois complet vs même mois l'an dernier
/// (même saison). Sans recul suffisant : vs mois précédent, signalé
/// comme non saisonnier.
pub fn report(store: &Store, now: i64) -> Result<Vec<PairReport>> {
    let a = month_index(now) - 1;
    let mut out = Vec::new();

    for p in pairs(store)? {
        let stats_a = month_stats(store, p.target.id, p.norm.id, a)?;
        if stats_a.is_empty() {
            continue;
        }
        let last_year = month_stats(store, p.target.id, p.norm.id, a - 12)?;
        let (b, season_safe) = if last_year.is_empty() {
            (a - 1, false)
        } else {
            (a - 12, true)
        };
        let stats_b = month_stats(store, p.target.id, p.norm.id, b)?;
        if stats_b.is_empty() {
            continue;
        }

        let edges = p.norm_kind.edges();
        let norm_unit = p.norm_kind.unit();
        let target_unit = Kind::from_str(&p.target.kind)
            .map(|k| k.unit_label())
            .unwrap_or("")
            .to_string();

        let map_a: HashMap<usize, (f64, i64)> = stats_a
            .iter()
            .map(|(bkt, vsum, n)| (*bkt, (vsum / *n as f64, *n)))
            .collect();
        let map_b: HashMap<usize, (f64, i64)> = stats_b
            .iter()
            .map(|(bkt, vsum, n)| (*bkt, (vsum / *n as f64, *n)))
            .collect();

        let mut rows = Vec::new();
        for (bkt, (avg_a, n_a)) in &map_a {
            if let Some((avg_b, n_b)) = map_b.get(bkt) {
                if *n_a >= MIN_N && *n_b >= MIN_N {
                    rows.push(ReportRow {
                        label: bucket_label(edges, norm_unit, *bkt),
                        avg_b: *avg_b,
                        avg_a: *avg_a,
                        delta: avg_a - avg_b,
                        n_b: *n_b,
                        n_a: *n_a,
                    });
                }
            }
        }
        rows.sort_by(|x, y| x.label.cmp(&y.label));

        out.push(PairReport {
            target_role: p.target.kind.clone(),
            target_label: p.target.label.clone(),
            target_chip: p.target.chip.clone(),
            target_unit,
            norm_label: p.norm.label.clone(),
            norm_unit: norm_unit.to_string(),
            month_a: month_label(a),
            month_b: month_label(b),
            season_safe,
            rows,
        });
    }

    Ok(out)
}

/// Seuil d'alerte par défaut selon l'unité du capteur mesuré (dérive
/// jugée anormale entre deux mêmes mois, à charge égale).
pub fn threshold_for(unit: &str) -> f64 {
    match unit.trim() {
        "°C" => 5.0,
        "RPM" => 300.0,
        _ => 20.0,
    }
}

// --- Calendrier (UTC, algorithme civil de H. Hinnant) ---

/// Indice de mois (année*12 + mois-1, UTC) d'un timestamp.
pub fn month_index(ts: i64) -> i64 {
    let days = ts.div_euclid(86400);
    let (y, m, _d) = civil_from_days(days);
    y * 12 + (m as i64 - 1)
}

/// Timestamp (UTC) du premier jour du mois d'indice donné.
pub fn month_start(mi: i64) -> i64 {
    let y = mi.div_euclid(12);
    let m = mi.rem_euclid(12) + 1;
    days_from_civil(y, m, 1) * 86400
}

pub fn month_label(mi: i64) -> String {
    format!("{:04}-{:02}", mi.div_euclid(12), mi.rem_euclid(12) + 1)
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collector::{Kind, SensorDef};
    use crate::storage::Store;
    use std::path::PathBuf;

    fn def(unit: &str, label: &str, kind: Kind, role: Option<&str>) -> SensorDef {
        SensorDef {
            chip: "test".into(),
            unit: unit.into(),
            label: label.into(),
            kind,
            role: role.map(String::from),
            path: PathBuf::from("/dev/null"),
        }
    }

    fn tmp_db(name: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("imonitor-a-{}-{name}.db", std::process::id()));
        let _ = std::fs::remove_file(&p);
        p
    }

    #[test]
    fn buckets_puissance_et_charge() {
        assert_eq!(bucket_index(POWER_EDGES, 3.0), 0);
        assert_eq!(bucket_index(POWER_EDGES, 10.0), 1);
        assert_eq!(bucket_index(POWER_EDGES, 75.0), 5);
        assert_eq!(bucket_index(POWER_EDGES, 999.0), 7);
        assert_eq!(bucket_index(LOAD_EDGES, 0.1), 0);
        assert_eq!(bucket_index(LOAD_EDGES, 0.7), 2);
        assert_eq!(bucket_label(POWER_EDGES, "W", 0), "<5 W");
        assert_eq!(bucket_label(POWER_EDGES, "W", 1), "5-15 W");
        assert_eq!(bucket_label(POWER_EDGES, "W", 7), ">=150 W");
        assert_eq!(bucket_label(LOAD_EDGES, "", 1), "0.25-0.5");
    }

    #[test]
    fn seuils_par_unite() {
        assert_eq!(threshold_for("°C"), 5.0);
        assert_eq!(threshold_for("RPM"), 300.0);
        assert_eq!(threshold_for(""), 20.0);
    }

    #[test]
    fn calendrier() {
        assert_eq!(month_index(0), 1970 * 12);
        assert_eq!(month_start(1970 * 12), 0);
        assert_eq!(month_start(2026 * 12), 1_767_225_600); // 2026-01-01 UTC
        assert_eq!(month_label(2026 * 12), "2026-01");
        for mi in [1970 * 12, 24000, 24312, 24511] {
            assert_eq!(month_index(month_start(mi)), mi, "roundtrip mois {mi}");
        }
    }

    /// Scénario complet : deux mois de janvier à charge égale, la machine
    /// « dérive » de +3,5 °C. Le rapport doit le mesurer.
    #[test]
    fn rapport_mesure_la_derive() {
        let db = tmp_db("report");
        let store = Store::open(&db).unwrap();

        let defs = vec![
            def("gpu", "junction", Kind::Temp, Some("gpu_junction")),
            def("gpu", "PPT", Kind::Power, Some("gpu_power")),
            def("gpu", "1", Kind::Fan, Some("gpu_fan")),
        ];
        let ids = store.register(&defs).unwrap();

        let mi_a = 2026 * 12; // janv. 2026
        let mi_b = mi_a - 12; // janv. 2025
        let insert_month = |mi: i64, temp: f64| {
            let base = month_start(mi) + 15 * 86400; // le 15, à midi
            for i in 0..60 {
                let ts = base + i * 60;
                store
                    .insert_sample(ts, &[(0, temp), (1, 10.0), (2, 800.0)], &ids)
                    .unwrap(); // 10 W -> tranche [5, 15)
            }
        };
        insert_month(mi_b, 40.0);
        insert_month(mi_a, 43.5);

        // Compactage : traite le palier 2 puis purge tout le brut.
        let now = month_start(mi_a + 1); // 1er févr. 2026
        store.compact(0, now).unwrap();

        let reports = report(&store, now).unwrap();
        assert_eq!(reports.len(), 2, "junction et fan, tous deux normalisés par PPT");

        let j = reports
            .iter()
            .find(|r| r.target_label == "junction")
            .expect("rapport junction");
        assert!(j.season_safe, "12 mois de recul -> même saison");
        assert_eq!(j.month_a, "2026-01");
        assert_eq!(j.month_b, "2025-01");
        assert_eq!(j.rows.len(), 1);
        let row = &j.rows[0];
        assert_eq!(row.label, "5-15 W");
        assert!((row.avg_b - 40.0).abs() < 1e-6);
        assert!((row.avg_a - 43.5).abs() < 1e-6);
        assert!((row.delta - 3.5).abs() < 1e-6);
        assert_eq!(row.n_a, 60);
        assert_eq!(row.n_b, 60);

        // Le watermark avance : un second compactage ne double rien
        // (les stats mensuelles de janvier restent n=60, pas 120).
        store.compact(0, month_start(mi_a + 2)).unwrap();
        let n: i64 = store
            .conn
            .query_row(
                "SELECT n FROM monthly WHERE sensor_id = ?1 AND month = ?2",
                params![ids[0], mi_a],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 60);
    }

    /// Sans recul d'un an : repli sur le mois précédent, signalé.
    #[test]
    fn rapport_hors_saison_quand_pas_de_recul() {
        let db = tmp_db("saison");
        let store = Store::open(&db).unwrap();

        let defs = vec![
            def("gpu", "junction", Kind::Temp, Some("gpu_junction")),
            def("gpu", "PPT", Kind::Power, Some("gpu_power")),
        ];
        let ids = store.register(&defs).unwrap();

        // Janvier et février 2026 seulement (pas de 2025).
        for (mi, temp) in [(2026 * 12, 40.0), (2026 * 12 + 1, 41.0)] {
            let base = month_start(mi) + 15 * 86400;
            for i in 0..60 {
                store
                    .insert_sample(base + i * 60, &[(0, temp), (1, 10.0)], &ids)
                    .unwrap();
            }
        }

        let now = month_start(2026 * 12 + 2); // 1er mars 2026
        store.compact(0, now).unwrap();
        let reports = report(&store, now).unwrap();
        assert_eq!(reports.len(), 1);
        let r = &reports[0];
        assert!(!r.season_safe);
        assert_eq!(r.month_a, "2026-02");
        assert_eq!(r.month_b, "2026-01");
        assert!((r.rows[0].delta - 1.0).abs() < 1e-6);
    }

    /// La bucketisation mensuelle fusionne par incréments : plusieurs
    /// passages ne comptent jamais deux fois le même échantillon.
    #[test]
    fn monthly_fusion_incrementale() {
        let db = tmp_db("inc");
        let store = Store::open(&db).unwrap();
        let defs = vec![
            def("gpu", "junction", Kind::Temp, Some("gpu_junction")),
            def("gpu", "PPT", Kind::Power, Some("gpu_power")),
        ];
        let ids = store.register(&defs).unwrap();

        let mi = 2026 * 12;
        let base = month_start(mi) + 15 * 86400;
        for i in 0..10 {
            store
                .insert_sample(base + i * 60, &[(0, 40.0), (1, 10.0)], &ids)
                .unwrap();
        }

        update_monthly(&store, base + 300).unwrap(); // 5 premiers échantillons
        update_monthly(&store, base + 1200).unwrap(); // les suivants
        update_monthly(&store, base + 5000).unwrap(); // ne double rien

        let n: i64 = store
            .conn
            .query_row(
                "SELECT n FROM monthly WHERE sensor_id = ?1 AND month = ?2",
                params![ids[0], mi],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 10, "10 échantillons comptés une seule fois");
    }

    #[test]
    fn fallback_charge_sans_rapl() {
        let db = tmp_db("loadnorm");
        let store = Store::open(&db).unwrap();
        // Pas de cpu_power : la charge doit être choisie comme normalisateur.
        let defs = vec![
            def("cpu", "Tctl", Kind::Temp, Some("cpu_tctl")),
            def("proc", "load1", Kind::Load, Some("load1")),
        ];
        let ids = store.register(&defs).unwrap();
        let mi = 2026 * 12;
        let base = month_start(mi) + 15 * 86400;
        for i in 0..60 {
            store
                .insert_sample(base + i * 60, &[(0, 40.0), (1, 0.3)], &ids)
                .unwrap();
        }
        store.compact(0, month_start(mi + 1)).unwrap();
        let pairs = pairs(&store).unwrap();
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].norm_kind, NormKind::Load);
    }
}
