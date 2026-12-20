//! CLI et daemon d'imonitor.
//!
//! Le daemon tourne au premier plan (géré par systemd) : il échantillonne
//! tous les capteurs, écrit dans SQLite et compacte le palier 0 une fois
//! par jour. Les autres sous-commandes lisent la même base en WAL.

use clap::{Parser, Subcommand};
use imonitor_core::collector::{self, Kind};
use imonitor_core::storage::Store;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

const SYSTEM_DB: &str = "/var/lib/imonitor/imonitor.db";

/// Choisit la base par défaut : la base système du service si elle existe et
/// est lisible (utilisateur membre du groupe `imonitor`), sinon la base
/// utilisateur. Évite que `imonitor status` lise une base perso vide alors
/// que le daemon système collecte dans `/var/lib/imonitor`.
fn choose_default_db(system_accessible: bool, home: Option<&str>) -> PathBuf {
    let system = PathBuf::from(SYSTEM_DB);
    if system_accessible {
        return system;
    }
    match home {
        Some(h) if h != "/root" => PathBuf::from(h).join(".local/share/imonitor/imonitor.db"),
        _ => system,
    }
}

fn default_db() -> PathBuf {
    let system = Path::new(SYSTEM_DB);
    let accessible = system.exists() && std::fs::File::open(system).is_ok();
    let home = std::env::var("HOME").ok();
    choose_default_db(accessible, home.as_deref())
}

#[derive(Parser)]
#[command(
    name = "imonitor",
    version,
    about = "Surveillance thermique longue durée : détecte quand il est temps de nettoyer la machine ou de refaire la pâte thermique."
)]
struct Cli {
    /// Chemin de la base SQLite
    #[arg(long, global = true)]
    db: Option<PathBuf>,

    /// Chemin du fichier de configuration TOML (défaut : /etc/imonitor.toml
    /// ou ~/.config/imonitor/imonitor.toml)
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Lance le daemon de collecte (à lancer via l'unité systemd)
    Daemon {
        /// Intervalle d'échantillonnage en secondes
        #[arg(long, default_value_t = 30)]
        interval: u64,
        /// Jours de conservation du brut (palier 0)
        #[arg(long, default_value_t = 30)]
        raw_days: u64,
    },
    /// Affiche les dernières valeurs et l'état de la base
    Status,
    /// Liste les capteurs découverts
    Sensors,
    /// Rapport de dérive : dernier mois complet vs même mois l'an dernier, à charge égale
    Report,
    /// Vérifie les seuils de dérive ; exit code 2 si alerte (scriptable)
    Alert {
        /// Seuil de dérive (défaut : 5 °C / 300 RPM selon le capteur)
        #[arg(long)]
        threshold: Option<f64>,
    },
    /// Test de charge standardisé : point de mesure « doré » avant/après entretien
    Checkup {
        /// Durée du test en secondes
        #[arg(long, default_value_t = 240)]
        duration: u64,
        /// Intervalle d'échantillonnage en secondes
        #[arg(long, default_value_t = 2)]
        interval: u64,
        /// Charge externe via sh -c (ex. bench GPU) au lieu du burn CPU intégré
        #[arg(long)]
        cmd: Option<String>,
    },
    /// Interface web locale en lecture seule (http://127.0.0.1:8642)
    Serve {
        /// Port d'écoute (127.0.0.1 uniquement)
        #[arg(long, default_value_t = 8642)]
        port: u16,
    },
    /// Compacte le palier 0 vers les agrégats horaires
    Compact {
        /// Jours de conservation du brut (palier 0)
        #[arg(long, default_value_t = 30)]
        raw_days: u64,
    },
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    let db = cli.db.unwrap_or_else(default_db);
    let cfg = match cli.config.as_deref() {
        Some(p) => imonitor_core::config::Config::load(p).unwrap_or_else(|e| {
            eprintln!("erreur : config {} : {e}", p.display());
            std::process::exit(1);
        }),
        None => imonitor_core::config::Config::discover_default(),
    };

    let result = match cli.cmd {
        Cmd::Daemon { interval, raw_days } => run_daemon(&db, &cfg, interval, raw_days),
        Cmd::Status => run_status(&db),
        Cmd::Sensors => run_sensors(&cfg),
        Cmd::Report => run_report(&db),
        Cmd::Alert { threshold } => run_alert(&db, threshold),
        Cmd::Checkup { duration, interval, cmd } => run_checkup(&db, &cfg, duration, interval, cmd),
        Cmd::Serve { port } => run_serve(&db, port),
        Cmd::Compact { raw_days } => run_compact(&db, raw_days),
    };

    if let Err(e) = result {
        eprintln!("erreur: {e}");
        std::process::exit(1);
    }
}

fn run_daemon(
    db: &Path,
    cfg: &imonitor_core::config::Config,
    interval: u64,
    raw_days: u64,
) -> Result<(), Box<dyn std::error::Error>> {
    let interval = interval.max(5);
    let mut coll = collector::Collector::discover()?;
    let n_over = coll.apply_overrides(cfg);
    if n_over > 0 {
        tracing::info!(overrides = n_over, "configuration appliquée");
    }
    let store = Store::open(db)?;
    let ids = store.register(coll.defs())?;

    tracing::info!(
        db = %db.display(),
        capteurs = ids.len(),
        interval = interval,
        "daemon imonitor démarré"
    );
    for d in coll.defs() {
        tracing::info!(
            chip = %d.chip,
            unit = %d.unit,
            label = %d.label,
            role = ?d.role,
            "capteur actif"
        );
    }

    loop {
        let ts = now();
        let (readings, errors) = coll.read_all(ts);
        let tuples: Vec<(usize, f64)> = readings.iter().map(|r| (r.idx, r.value)).collect();
        store.insert_sample(ts, &tuples, &ids)?;

        for e in &errors {
            tracing::warn!("capteur illisible: {e}");
        }

        if store.should_compact(ts)? {
            match store.compact(raw_days, ts) {
                Ok(s) => tracing::info!(
                    purgés = s.deleted_samples,
                    agrégats = s.aggregated_rows,
                    "compactage effectué"
                ),
                Err(e) => tracing::error!("compactage échoué: {e}"),
            }
        }

        std::thread::sleep(Duration::from_secs(interval));
    }
}

fn run_status(db: &Path) -> Result<(), Box<dyn std::error::Error>> {
    if !db.exists() {
        println!("base absente : {}", db.display());
        println!("lance d'abord `imonitor daemon` (ou installe l'unité systemd)");
        return Ok(());
    }
    let store = Store::open_read_only(db)?;
    let n = now();

    let rows = store.latest()?;
    let maxes = store.recent_max(n - 3600)?;
    let max_of = |unit: &str, label: &str| -> Option<f64> {
        maxes
            .iter()
            .find(|m| m.unit == unit && m.label == label)
            .map(|m| m.max)
    };
    println!("dernières valeurs (max sur la dernière heure) :");
    for r in &rows {
        let tag = r.role.clone().unwrap_or_else(|| r.kind.clone());
        let unit = Kind::from_str(&r.kind)
            .map(|k| k.unit_label())
            .unwrap_or("");
        let m = max_of(&r.unit, &r.label);
        println!(
            "  {:<12} {:<14} {:<10} {:>7.1} {:<3} max {:>7} {}",
            tag,
            r.chip,
            r.label,
            r.value,
            unit,
            m.map(|v| format!("{v:.1}")).unwrap_or_else(|| "—".into()),
            age_str(n, r.ts)
        );
    }

    let (count, oldest) = store.sample_stats()?;
    let size = store.db_size()?;
    println!();
    println!("base           : {}", db.display());
    println!("taille         : {}", bytes_str(size));
    println!("échantillons   : {count}");
    if let Some(o) = oldest {
        println!("plus ancien     : {}", age_str(n, o));
    }
    Ok(())
}

fn run_sensors(cfg: &imonitor_core::config::Config) -> Result<(), Box<dyn std::error::Error>> {
    let mut coll = collector::Collector::discover()?;
    let n_over = coll.apply_overrides(cfg);
    if n_over > 0 {
        println!("configuration : {n_over} override(s) appliqué(s)");
    }
    let defs = coll.defs();
    println!("{} capteur(s) découvert(s) :", defs.len());
    for d in defs {
        println!(
            "  {:<6} {:<14} {:<14} {:<10} {}",
            d.kind.as_str(),
            d.chip,
            d.unit,
            d.label,
            d.role.as_deref().unwrap_or("-")
        );
    }
    if !defs.iter().any(|d| d.chip == "rapl") {
        println!();
        println!("note : RAPL illisible depuis cet utilisateur — la puissance CPU ne sera pas");
        println!("collectée ; le CPU sera normalisé par la charge (loadavg).");
        println!("Voir README, section « Mesure de la puissance CPU ».");
    }
    Ok(())
}

fn run_report(db: &Path) -> Result<(), Box<dyn std::error::Error>> {
    if !db.exists() {
        println!("base absente : {}", db.display());
        println!("lance d'abord `imonitor daemon` (ou installe l'unité systemd)");
        return Ok(());
    }
    let store = Store::open_read_only(db)?;
    let reports = imonitor_core::analysis::report(&store, now())?;

    if reports.is_empty() {
        let pairs = imonitor_core::analysis::pairs(&store)?;
        if pairs.is_empty() {
            println!("aucune paire capteur/normalisateur disponible sur cette machine");
        } else {
            println!("{} paire(s) capteur/normalisateur suivie(s), mais pas assez de recul pour un rapport :", pairs.len());
            println!("il faut deux mois complets de collecte (le premier rapport compare mois-1 vs mois-2).");
        }
        return Ok(());
    }

    let mut any_rows = false;
    for p in &reports {
        if p.rows.is_empty() {
            continue;
        }
        any_rows = true;
        println!("{} ({}) — normalisé par {} :", p.target_label, p.target_chip, p.norm_label);
        let season = if p.season_safe {
            "même saison"
        } else {
            "HORS SAISON : pas encore 12 mois de recul"
        };
        println!("  {} vs {} ({})", p.month_a, p.month_b, season);
        for r in &p.rows {
            println!(
                "    {:<10} {:>7.1} → {:>7.1} {}  ({:+.1}{})  n={}/{}",
                r.label,
                r.avg_b,
                r.avg_a,
                p.target_unit.trim(),
                r.delta,
                p.target_unit.trim(),
                r.n_a,
                r.n_b
            );
        }
        println!();
    }

    if !any_rows {
        println!("pas encore assez de données mensuelles : le premier rapport");
        println!("compare deux mois complets, soit ~2 mois de collecte.");
    }
    Ok(())
}

/// Alertes : uniquement sur les comparaisons de même saison (sinon trop de
/// faux positifs estivaux). Exit code 2 si au moins un seuil est dépassé.
fn run_alert(db: &Path, threshold: Option<f64>) -> Result<(), Box<dyn std::error::Error>> {
    if !db.exists() {
        println!("base absente : {}", db.display());
        std::process::exit(1);
    }
    let store = Store::open_read_only(db)?;
    let reports = imonitor_core::analysis::report(&store, now())?;

    let mut violations = Vec::new();
    for p in &reports {
        if !p.season_safe {
            continue;
        }
        let th = threshold.unwrap_or_else(|| imonitor_core::analysis::threshold_for(&p.target_unit));
        for r in &p.rows {
            if r.delta >= th {
                violations.push(format!(
                    "{} ({}) à {} : {:+.1}{} (seuil {th}) — n={}/{}",
                    p.target_label,
                    p.target_chip,
                    r.label,
                    r.delta,
                    p.target_unit.trim(),
                    r.n_a,
                    r.n_b
                ));
            }
        }
    }

    if violations.is_empty() {
        println!("aucune alerte : dérive sous les seuils sur les fenêtres de même saison");
        Ok(())
    } else {
        for v in &violations {
            println!("ALERTE : {v}");
        }
        println!("{} alerte(s) — entretien à envisager (nettoyage, pâte thermique)", violations.len());
        std::process::exit(2);
    }
}

#[allow(clippy::too_many_arguments)]
fn run_checkup(
    db: &Path,
    cfg: &imonitor_core::config::Config,
    duration: u64,
    interval: u64,
    cmd: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let duration = duration.clamp(5, 3600);
    let interval = interval.clamp(1, 60);

    let store = match Store::open(db) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("erreur : {e}");
            eprintln!("la base n'est pas accessible en écriture ; pour celle du service :");
            eprintln!("  sudo -u imonitor /usr/local/bin/imonitor checkup --db {}", db.display());
            return Err(e.into());
        }
    };
    let mut coll = collector::Collector::discover()?;
    coll.apply_overrides(cfg);
    let defs = coll.defs().to_vec();
    let ids = store.register(coll.defs())?;

    let kind = match &cmd {
        Some(c) => format!("cmd:{c}"),
        None => "cpu-burn".to_string(),
    };
    if cmd.is_none() {
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
        println!("charge CPU ({threads} threads) pendant {duration} s — Ctrl+C pour annuler");
    } else {
        println!("charge externe `sh -c {}` (max {duration} s) — Ctrl+C pour annuler", cmd.as_deref().unwrap_or(""));
    }

    let cfg = imonitor_core::checkup::CheckupConfig {
        kind: kind.clone(),
        duration_s: duration,
        interval_s: interval,
        cmd: cmd.clone(),
    };
    let result = imonitor_core::checkup::run(&store, &mut coll, &ids, &cfg, &|elapsed, vals| {
        let parts: Vec<String> = vals
            .iter()
            .map(|(i, v)| format!("{}={:.1}", defs[*i].label, v))
            .collect();
        print!("\r  [{elapsed:4} s] {}   ", parts.join("  "));
        use std::io::Write;
        let _ = std::io::stdout().flush();
    })?;
    println!();

    let unit_of = |s: &imonitor_core::checkup::CheckupSensor| {
        imonitor_core::collector::Kind::from_str(&s.kind)
            .map(|k| k.unit_label())
            .unwrap_or("")
    };
    println!("checkup terminé ({kind}, {} s) — plateau = moyenne sur la dernière minute :", result.duration_s);
    for s in &result.sensors {
        println!(
            "  {:<10} {:<12} plateau {:>7.1}{}  max {:>7.1}{}  fin {:>7.1}{}",
            s.role.clone().unwrap_or_else(|| s.kind.clone()),
            s.label,
            s.avg_plateau, unit_of(s),
            s.max, unit_of(s),
            s.end, unit_of(s),
        );
    }

    if let Some(prev) = imonitor_core::checkup::previous(&store, &kind, result.ts)? {
        println!();
        println!("comparaison avec le checkup précédent ({}) :", age_str(now(), prev.ts));
        for s in &result.sensors {
            if let Some(p) = prev
                .sensors
                .iter()
                .find(|p| p.unit == s.unit && p.label == s.label)
            {
                let d = s.avg_plateau - p.avg_plateau;
                println!(
                    "  {:<10} {:>7.1} → {:>7.1}{}  ({d:+.1}{})",
                    s.label,
                    p.avg_plateau,
                    s.avg_plateau,
                    unit_of(s),
                    unit_of(s),
                );
            }
        }
        println!("un écart positif durable sur le plateau = entretien à envisager (poussière, pâte).");
    } else {
        println!("premier checkup de ce type : il servira de référence pour les suivants.");
    }
    Ok(())
}

/// Interface web locale : lecture seule, 127.0.0.1 uniquement.
fn run_serve(db: &Path, port: u16) -> Result<(), Box<dyn std::error::Error>> {
    if !db.exists() {
        println!("base absente : {}", db.display());
        println!("lance d'abord `imonitor daemon` (ou installe l'unité systemd)");
        return Ok(());
    }
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    imonitor_core::web::serve(db, addr)?;
    Ok(())
}

fn run_compact(db: &Path, raw_days: u64) -> Result<(), Box<dyn std::error::Error>> {
    let store = Store::open(db)?;
    let stats = store.compact(raw_days, now())?;
    println!(
        "compactage : {} échantillons purgés, {} agrégats horaires",
        stats.deleted_samples, stats.aggregated_rows
    );
    println!("taille de la base : {}", bytes_str(store.db_size()?));
    Ok(())
}

fn age_str(now: i64, ts: i64) -> String {
    let d = (now - ts).max(0);
    if d < 60 {
        format!("il y a {d} s")
    } else if d < 3600 {
        format!("il y a {} min", d / 60)
    } else if d < 86400 {
        format!("il y a {} h", d / 3600)
    } else {
        format!("il y a {} j", d / 86400)
    }
}

fn bytes_str(b: u64) -> String {
    if b < 1024 {
        format!("{b} o")
    } else if b < 1024 * 1024 {
        format!("{:.1} KiB", b as f64 / 1024.0)
    } else {
        format!("{:.1} MiB", b as f64 / (1024.0 * 1024.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_par_defaut() {
        // Base système accessible : prioritaire, même pour un utilisateur non-root.
        assert_eq!(
            choose_default_db(true, Some("/home/alice")),
            PathBuf::from(SYSTEM_DB)
        );
        // Sinon repli sur la base utilisateur.
        assert_eq!(
            choose_default_db(false, Some("/home/alice")),
            PathBuf::from("/home/alice/.local/share/imonitor/imonitor.db")
        );
        // Root sans base système : chemin système.
        assert_eq!(
            choose_default_db(false, Some("/root")),
            PathBuf::from(SYSTEM_DB)
        );
    }
}
