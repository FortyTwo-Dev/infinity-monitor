//! Stockage SQLite à paliers :
//!
//! - Palier 0 : échantillons bruts (`samples`), 30 s de résolution, purge
//!   après `raw-days` (30 jours par défaut).
//! - Palier 1 : agrégats horaires min/avg/max (`hourly`), conservés
//!   indéfiniment.
//! - Palier 2 (prévu) : stats mensuelles bucketisées par tranche de
//!   puissance, pour la comparaison "juillet vs juillet à charge égale".
//!
//! La base utilise `auto_vacuum INCREMENTAL` pour que la purge du palier 0
//! rende réellement l'espace au disque (un simple DELETE ne le fait pas).

use rusqlite::{params, Connection};
use std::fs;
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS sensors (
    id    INTEGER PRIMARY KEY,
    unit  TEXT NOT NULL,
    chip  TEXT NOT NULL,
    label TEXT NOT NULL,
    kind  TEXT NOT NULL,
    role  TEXT,
    UNIQUE (unit, label)
);
-- Palier 0 : brut à la résolution de collecte.
CREATE TABLE IF NOT EXISTS samples (
    sensor_id INTEGER NOT NULL REFERENCES sensors(id),
    ts        INTEGER NOT NULL,
    value     REAL    NOT NULL,
    PRIMARY KEY (sensor_id, ts)
) WITHOUT ROWID;
-- Palier 1 : agrégats horaires.
CREATE TABLE IF NOT EXISTS hourly (
    sensor_id INTEGER NOT NULL,
    hour_ts   INTEGER NOT NULL,
    vmin      REAL    NOT NULL,
    vavg      REAL    NOT NULL,
    vmax      REAL    NOT NULL,
    n         INTEGER NOT NULL,
    PRIMARY KEY (sensor_id, hour_ts)
) WITHOUT ROWID;
-- Palier 2 : stats mensuelles bucketisées par tranche du normalisateur
-- (puissance ou charge) — la structure de corrélation pour le rapport.
CREATE TABLE IF NOT EXISTS monthly (
    sensor_id INTEGER NOT NULL,
    norm_id   INTEGER NOT NULL,
    month     INTEGER NOT NULL,
    bucket    INTEGER NOT NULL,
    vsum      REAL    NOT NULL,
    vmax      REAL    NOT NULL,
    n         INTEGER NOT NULL,
    PRIMARY KEY (sensor_id, norm_id, month, bucket)
) WITHOUT ROWID;
-- Points de mesure standardisés (checkups) : test de charge volontaire,
-- jamais compactés — ce sont les échantillons « dorés » du protocole
-- avant/après entretien.
CREATE TABLE IF NOT EXISTS checkups (
    id         INTEGER PRIMARY KEY,
    ts         INTEGER NOT NULL,
    kind       TEXT NOT NULL,
    duration_s INTEGER NOT NULL,
    result     TEXT NOT NULL
);
PRAGMA user_version = 2;
";

/// Statistiques d'un compactage.
#[derive(Debug, Clone, Copy)]
pub struct CompactionStats {
    pub deleted_samples: usize,
    pub aggregated_rows: usize,
}

/// Une ligne "dernière valeur" pour `status`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct LatestRow {
    pub unit: String,
    pub chip: String,
    pub label: String,
    pub kind: String,
    pub role: Option<String>,
    pub ts: i64,
    pub value: f64,
}

/// Une ligne "maximum sur fenêtre" pour `status`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct MaxRow {
    pub unit: String,
    pub chip: String,
    pub label: String,
    pub kind: String,
    pub role: Option<String>,
    pub max: f64,
}

pub struct Store {
    pub conn: Connection,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path)?;
        // auto_vacuum ne s'applique qu'aux bases vides : à définir avant le
        // schéma. Sans effet (mais sans erreur) sur une base existante déjà
        // créée avec ce même réglage.
        conn.execute_batch(
            "PRAGMA auto_vacuum = INCREMENTAL;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 5000;",
        )?;
        conn.execute_batch(SCHEMA)?;
        Ok(Store { conn })
    }

    /// Ouverture en lecture seule, pour les commandes de consultation
    /// (`status`, `report`, `alert`). Fonctionne sur une base WAL même sans
    /// droits d'écriture, tant que le daemon détient le `-shm`.
    /// Ne crée pas la base, n'applique pas le schéma.
    pub fn open_read_only(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        conn.execute_batch("PRAGMA busy_timeout = 5000;")?;
        Ok(Store { conn })
    }

    /// Enregistre (ou met à jour) les capteurs découverts et renvoie leurs
    /// ids SQLite, alignés sur l'ordre des définitions.
    pub fn register(&self, defs: &[crate::collector::SensorDef]) -> Result<Vec<i64>> {
        let mut ids = Vec::with_capacity(defs.len());
        for d in defs {
            self.conn.execute(
                "INSERT INTO sensors (unit, chip, label, kind, role)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (unit, label) DO UPDATE SET role = excluded.role",
                params![d.unit, d.chip, d.label, d.kind.as_str(), d.role],
            )?;
            let id: i64 = self.conn.query_row(
                "SELECT id FROM sensors WHERE unit = ?1 AND label = ?2",
                params![d.unit, d.label],
                |r| r.get(0),
            )?;
            ids.push(id);
        }
        Ok(ids)
    }

    /// Insère un échantillon complet (tous les capteurs, même seconde).
    pub fn insert_sample(&self, ts: i64, readings: &[(usize, f64)], ids: &[i64]) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut stmt =
                tx.prepare("INSERT OR REPLACE INTO samples (sensor_id, ts, value) VALUES (?1, ?2, ?3)")?;
            for (idx, value) in readings {
                stmt.execute(params![ids[*idx], ts, value])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Dernière valeur connue de chaque capteur.
    pub fn latest(&self) -> Result<Vec<LatestRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT s.unit, s.chip, s.label, s.kind, s.role, v.ts, v.value
             FROM sensors s
             JOIN samples v ON v.sensor_id = s.id
             WHERE v.ts = (SELECT MAX(ts) FROM samples WHERE sensor_id = s.id)
             ORDER BY s.kind, s.role, s.unit, s.label",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(LatestRow {
                unit: r.get(0)?,
                chip: r.get(1)?,
                label: r.get(2)?,
                kind: r.get(3)?,
                role: r.get(4)?,
                ts: r.get(5)?,
                value: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Maximum de chaque capteur sur une fenêtre récente (« qu'est-ce que
    /// ça a atteint pendant la dernière heure ? »).
    pub fn recent_max(&self, since_ts: i64) -> Result<Vec<MaxRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT s.unit, s.chip, s.label, s.kind, s.role, MAX(v.value)
             FROM sensors s
             JOIN samples v ON v.sensor_id = s.id
             WHERE v.ts >= ?1
             GROUP BY s.id
             ORDER BY s.kind, s.role, s.unit, s.label",
        )?;
        let rows = stmt.query_map(params![since_ts], |r| {
            Ok(MaxRow {
                unit: r.get(0)?,
                chip: r.get(1)?,
                label: r.get(2)?,
                kind: r.get(3)?,
                role: r.get(4)?,
                max: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Nombre total d'échantillons bruts et le plus ancien.
    pub fn sample_stats(&self) -> Result<(i64, Option<i64>)> {
        let count: i64 = self.conn.query_row("SELECT COUNT(*) FROM samples", [], |r| r.get(0))?;
        let oldest: Option<i64> =
            self.conn.query_row("SELECT MIN(ts) FROM samples", [], |r| r.get(0))?;
        Ok((count, oldest))
    }

    /// Taille de la base (pages × taille de page).
    pub fn db_size(&self) -> Result<u64> {
        let page_size: i64 = self.conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
        let page_count: i64 = self.conn.query_row("PRAGMA page_count", [], |r| r.get(0))?;
        Ok((page_size * page_count) as u64)
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        let mut stmt = self.conn.prepare("SELECT value FROM meta WHERE key = ?1")?;
        let mut rows = stmt.query(params![key])?;
        Ok(match rows.next()? {
            Some(row) => Some(row.get(0)?),
            None => None,
        })
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Enregistre un point de mesure standardisé (checkup).
    pub fn insert_checkup(&self, ts: i64, kind: &str, duration_s: u64, result: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO checkups (ts, kind, duration_s, result) VALUES (?1, ?2, ?3, ?4)",
            params![ts, kind, duration_s, result],
        )?;
        Ok(())
    }

    /// Dernier checkup du même type avant `before_ts`.
    pub fn last_checkup(&self, kind: &str, before_ts: i64) -> Result<Option<(i64, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT ts, result FROM checkups
             WHERE kind = ?1 AND ts < ?2 ORDER BY ts DESC LIMIT 1",
        )?;
        let mut rows = stmt.query(params![kind, before_ts])?;
        Ok(match rows.next()? {
            Some(r) => Some((r.get(0)?, r.get(1)?)),
            None => None,
        })
    }

    /// Checkups les plus récents (pour l'interface web).
    pub fn list_checkups(&self, limit: u64) -> Result<Vec<(i64, String, u64, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT ts, kind, duration_s, result FROM checkups
             ORDER BY ts DESC LIMIT ?1",
        )?;
        let mut rows = stmt.query(params![limit])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?));
        }
        Ok(out)
    }

    /// Vrai s'il faut compacter : jamais fait, ou fait il y a plus de 6 h.
    /// Cadence courte : le palier 2 doit rester à jour pour que le dernier
    /// mois complet du rapport soit intégralement traité.
    pub fn should_compact(&self, now: i64) -> Result<bool> {
        Ok(match self.get_meta("last_compact")? {
            None => true,
            Some(v) => now - v.parse::<i64>().unwrap_or(0) > 6 * 3600,
        })
    }

    /// Compactage : agrège le palier 0 vers les paliers 1 et 2 puis purge
    /// le brut antérieur à `keep_days`, et rend l'espace au disque.
    /// Idempotent.
    pub fn compact(&self, keep_days: u64, now: i64) -> Result<CompactionStats> {
        let cutoff = align_hour(now - keep_days as i64 * 86400);

        // Palier 2 : bucketisation mensuelle du brut, jusqu'à maintenant,
        // par fusion incrémentale (watermark + upsert somme) — indépendant
        // de la purge. Si on ne traitait que la fenêtre purgée, le
        // « dernier mois complet » du rapport ne serait jamais complet.
        crate::analysis::update_monthly(self, now)?;

        // Agrège le brut sur le point d'être purgé dans le palier 1.
        // Pas de DELETE sur `hourly` : l'historique horaire est conservé
        // indéfiniment. INSERT OR REPLACE suffit à l'idempotence — cutoff
        // étant aligné sur l'heure, chaque heure est agrégée en entier, puis
        // son brut est purgé dans la même transaction. Un second compactage
        // au même cutoff ne trouve plus de brut et laisse l'historique intact.
        let tx = self.conn.unchecked_transaction()?;
        let aggregated = tx.execute(
            "INSERT OR REPLACE INTO hourly (sensor_id, hour_ts, vmin, vavg, vmax, n)
             SELECT sensor_id, (ts / 3600) * 3600,
                    MIN(value), AVG(value), MAX(value), COUNT(*)
             FROM samples
             WHERE ts < ?1
             GROUP BY sensor_id, (ts / 3600) * 3600",
            params![cutoff],
        )?;
        let deleted = tx.execute("DELETE FROM samples WHERE ts < ?1", params![cutoff])?;
        tx.commit()?;

        self.conn
            .execute_batch("PRAGMA incremental_vacuum; PRAGMA wal_checkpoint(TRUNCATE);")?;

        self.set_meta("last_compact", &now.to_string())?;

        Ok(CompactionStats {
            deleted_samples: deleted,
            aggregated_rows: aggregated,
        })
    }
}

fn align_hour(ts: i64) -> i64 {
    (ts / 3600) * 3600
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collector::{Kind, SensorDef};
    use std::path::PathBuf;

    fn tmp_db(name: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("imonitor-test-{}-{name}.db", std::process::id()));
        let _ = fs::remove_file(&p);
        p
    }

    fn fake_def() -> SensorDef {
        SensorDef {
            chip: "test".into(),
            unit: "t0".into(),
            label: "Tctl".into(),
            kind: Kind::Temp,
            role: Some("cpu_tctl".into()),
            path: PathBuf::from("/dev/null"),
        }
    }

    #[test]
    fn register_insert_latest_compact() {
        let db = tmp_db("flow");
        let store = Store::open(&db).unwrap();
        let ids = store.register(&[fake_def()]).unwrap();
        assert_eq!(ids.len(), 1);

        // Deux heures d'échantillons dans le passé, base alignée à l'heure
        // (le cutoff de compactage est aligné à l'heure).
        let base = 3600 * 300;
        for i in 0..120 {
            store
                .insert_sample(base + i * 60, &[(0, 40.0 + i as f64 * 0.1)], &ids)
                .unwrap();
        }

        let rows = store.latest().unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].value > 50.0);
        assert_eq!(rows[0].role.as_deref(), Some("cpu_tctl"));

        let (count, oldest) = store.sample_stats().unwrap();
        assert_eq!(count, 120);
        assert_eq!(oldest, Some(base));

        // Compactage : tout le brut est antérieur au cutoff.
        let stats = store.compact(0, base + 7200).unwrap();
        assert_eq!(stats.deleted_samples, 120);
        assert!(stats.aggregated_rows >= 2);

        let (count, _oldest) = store.sample_stats().unwrap();
        assert_eq!(count, 0);

        let hours: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM hourly", [], |r| r.get(0))
            .unwrap();
        assert_eq!(hours, 2);

        // Idempotent : un second compactage ne change rien, et surtout ne
        // doit pas effacer les agrégats horaires déjà écrits.
        let stats2 = store.compact(0, base + 7200).unwrap();
        assert_eq!(stats2.deleted_samples, 0);
        assert_eq!(stats2.aggregated_rows, 0);
        let hours: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM hourly", [], |r| r.get(0))
            .unwrap();
        assert_eq!(hours, 2, "un second compactage ne doit pas vider hourly");
    }

    #[test]
    fn hourly_conserve_historique_entre_compactages() {
        let db = tmp_db("hourly-history");
        let store = Store::open(&db).unwrap();
        let ids = store.register(&[fake_def()]).unwrap();

        let base = 3600 * 1000;
        let fill_hour = |start: i64, value: f64| {
            for i in 0..60 {
                store
                    .insert_sample(start + i * 60, &[(0, value + i as f64)], &ids)
                    .unwrap();
            }
        };

        // Deux heures complètes, puis compactage : elles passent en palier 1.
        fill_hour(base, 40.0);
        fill_hour(base + 3600, 50.0);
        let s1 = store.compact(0, base + 7200).unwrap();
        assert_eq!(s1.deleted_samples, 120);
        assert_eq!(s1.aggregated_rows, 2);

        // Une heure de plus, compactage suivant : l'historique précédent doit
        // rester et la nouvelle heure s'ajouter.
        fill_hour(base + 7200, 60.0);
        let s2 = store.compact(0, base + 10800).unwrap();
        assert_eq!(s2.deleted_samples, 60);
        assert_eq!(s2.aggregated_rows, 1);

        let hours: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM hourly", [], |r| r.get(0))
            .unwrap();
        assert_eq!(hours, 3, "les agrégats horaires plus anciens sont conservés");

        let (vmin, vavg, vmax, n): (f64, f64, f64, i64) = store
            .conn
            .query_row(
                "SELECT vmin, vavg, vmax, n FROM hourly WHERE sensor_id = ?1 AND hour_ts = ?2",
                params![ids[0], base],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(vmin, 40.0);
        assert_eq!(vmax, 99.0);
        assert_eq!(n, 60);
        assert!((vavg - 69.5).abs() < 1e-9);
    }

    #[test]
    fn meta_et_compact_cadence() {
        let db = tmp_db("meta");
        let store = Store::open(&db).unwrap();
        assert!(store.should_compact(1000).unwrap());
        store.set_meta("last_compact", "1000").unwrap();
        assert!(!store.should_compact(1000 + 5 * 3600).unwrap());
        assert!(store.should_compact(1000 + 7 * 3600).unwrap());
        assert_eq!(
            store.get_meta("last_compact").unwrap().as_deref(),
            Some("1000")
        );
    }

    #[test]
    fn register_meme_capteur_stable() {
        let db = tmp_db("stable");
        let store = Store::open(&db).unwrap();
        let a = store.register(&[fake_def()]).unwrap();
        let b = store.register(&[fake_def()]).unwrap();
        assert_eq!(a, b, "redécouvrir un capteur ne doit pas le dupliquer");
    }

    #[test]
    fn recent_max_sur_fenetre() {
        let db = tmp_db("rmax");
        let store = Store::open(&db).unwrap();
        let ids = store.register(&[fake_def()]).unwrap();
        // Un échantillon récent à 40, un ancien à 90 hors fenêtre.
        store.insert_sample(1000, &[(0, 90.0)], &ids).unwrap();
        store.insert_sample(5000, &[(0, 40.0)], &ids).unwrap();
        let maxes = store.recent_max(2000).unwrap();
        assert_eq!(maxes.len(), 1);
        assert_eq!(maxes[0].max, 40.0, "l'échantillon hors fenêtre ne compte pas");
        let maxes = store.recent_max(0).unwrap();
        assert_eq!(maxes[0].max, 90.0);
    }

    #[test]
    fn ouverture_lecture_seule() {
        let db = tmp_db("ro");
        {
            let store = Store::open(&db).unwrap();
            let ids = store.register(&[fake_def()]).unwrap();
            store.insert_sample(1000, &[(0, 42.0)], &ids).unwrap();
        }
        let ro = Store::open_read_only(&db).unwrap();
        let rows = ro.latest().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].value, 42.0);
        // Une écriture doit être refusée sur une connexion lecture seule.
        assert!(ro.conn.execute("DELETE FROM samples", []).is_err());
        // Ouvrir en lecture seule une base inexistante doit échouer.
        let mut absent = db.clone();
        absent.set_file_name("absente.db");
        assert!(Store::open_read_only(&absent).is_err());
    }
}
