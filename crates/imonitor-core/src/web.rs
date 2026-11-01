//! Interface web locale, lecture seule.
//!
//! Zéro dépendance : serveur HTTP/1.1 minimal (`std::net`), JSON via
//! serde, page embarquée dans le binaire. Chaque requête ouvre sa propre
//! connexion SQLite en lecture seule — le daemon peut écrire
//! simultanément (WAL).
//!
//! Écoute sur 127.0.0.1 uniquement : interface locale, jamais exposée au
//! réseau. Routes :
//!
//! - `/`            : tableau de bord (HTML)
//! - `/api/status`  : dernières valeurs + volumétrie
//! - `/api/report`  : rapport de dérive (mois vs mois, à charge égale)
//! - `/api/checkups`: points de mesure standardisés

use crate::checkup::CheckupResult;
use crate::storage::{Result, Store};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const INDEX_HTML: &str = include_str!("web/index.html");

pub fn serve(db: &Path, addr: SocketAddr) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr)?;
    eprintln!("imonitor serve : http://{addr}/ (lecture seule, local uniquement)");
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let db = db.to_path_buf();
        std::thread::spawn(move || {
            let _ = handle(stream, &db);
        });
    }
    Ok(())
}

fn now_ts() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn handle(mut stream: TcpStream, db: &Path) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut buf = [0u8; 8192];
    let n = stream.read(&mut buf)?;
    let request = String::from_utf8_lossy(&buf[..n]);
    let first_line = request.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");

    let (status, ctype, body) = if method != "GET" {
        (405, "application/json", "{\"error\":\"GET uniquement\"}".to_string())
    } else {
        route(path, db)
    };
    respond(&mut stream, status, ctype, &body)
}

fn route(path: &str, db: &Path) -> (u16, &'static str, String) {
    let json = "application/json; charset=utf-8";
    match path {
        "/" | "/index.html" => (200, "text/html; charset=utf-8", INDEX_HTML.to_string()),
        "/api/status" => match status_json(db) {
            Ok(s) => (200, json, s),
            Err(e) => (500, json, format!("{{\"error\":\"{e}\"}}")),
        },
        "/api/report" => match report_json(db) {
            Ok(s) => (200, json, s),
            Err(e) => (500, json, format!("{{\"error\":\"{e}\"}}")),
        },
        "/api/checkups" => match checkups_json(db) {
            Ok(s) => (200, json, s),
            Err(e) => (500, json, format!("{{\"error\":\"{e}\"}}")),
        },
        _ => (404, json, "{\"error\":\"route inconnue\"}".to_string()),
    }
}

fn status_json(db: &Path) -> Result<String> {
    let store = Store::open_read_only(db)?;
    let latest = store.latest()?;
    let (count, oldest) = store.sample_stats()?;
    let size = store.db_size()?;
    Ok(serde_json::json!({
        "now": now_ts(),
        "samples": count,
        "oldest_ts": oldest,
        "db_size_bytes": size,
        "latest": latest,
    })
    .to_string())
}

fn report_json(db: &Path) -> Result<String> {
    let store = Store::open_read_only(db)?;
    let reports = crate::analysis::report(&store, now_ts())?;
    Ok(serde_json::to_string(&reports)?)
}

fn checkups_json(db: &Path) -> Result<String> {
    let store = Store::open_read_only(db)?;
    let rows = store.list_checkups(50)?;
    let out: Vec<CheckupResult> = rows
        .iter()
        .map(|(_, _, _, result)| serde_json::from_str(result))
        .collect::<serde_json::Result<_>>()?;
    Ok(serde_json::to_string(&out)?)
}

fn respond(stream: &mut TcpStream, status: u16, ctype: &str, body: &str) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        405 => "Method Not Allowed",
        500 => "Internal Server Error",
        _ => "OK",
    };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collector::{Kind, SensorDef};
    use std::path::PathBuf;

    fn tmp_db(name: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("imonitor-w-{}-{name}.db", std::process::id()));
        let _ = std::fs::remove_file(&p);
        p
    }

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

    /// Le serveur répond sur toutes les routes, en lecture seule.
    #[test]
    fn serveur_web_endpoints() {
        let db = tmp_db("ep");
        {
            let store = Store::open(&db).unwrap();
            let ids = store
                .register(&[def("gpu", "junction", Kind::Temp, Some("gpu_junction"))])
                .unwrap();
            store.insert_sample(1000, &[(0, 42.0)], &ids).unwrap();
            store
                .insert_checkup(1000, "cpu-burn", 60, r#"{"ts":1000,"duration_s":60,"kind":"cpu-burn","sensors":[]}"#)
                .unwrap();
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let db2 = db.clone();
        std::thread::spawn(move || {
            let _ = serve(&db2, addr);
        });

        let get = |path: &str| -> (String, String) {
            for _ in 0..500 {
                if let Ok(mut s) = TcpStream::connect(addr) {
                    write!(s, "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").unwrap();
                    let mut out = String::new();
                    s.read_to_string(&mut out).unwrap();
                    let mut parts = out.splitn(2, "\r\n\r\n");
                    let head = parts.next().unwrap_or_default().to_string();
                    let body = parts.next().unwrap_or_default().to_string();
                    return (head, body);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            panic!("serveur web injoignable sur {addr}");
        };

        let (head, body) = get("/api/status");
        assert!(head.contains("200"), "{head}");
        assert!(body.contains("\"samples\":1"), "{body}");
        assert!(body.contains("\"value\":42"), "{body}");

        let (head, body) = get("/");
        assert!(head.contains("200"), "{head}");
        assert!(body.contains("imonitor"), "la page doit être servie");

        let (head, body) = get("/api/checkups");
        assert!(head.contains("200"), "{head}");
        assert!(body.contains("cpu-burn"), "{body}");

        let (head, _body) = get("/api/report");
        assert!(head.contains("200"), "rapport vide mais valide : {head}");

        let (head, _) = get("/route-inconnue");
        assert!(head.contains("404"), "{head}");
    }
}
