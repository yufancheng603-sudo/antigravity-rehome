use super::{models::*, storage};
use crate::core::models::RecoveryStatus;
use chrono::Utc;
use rusqlite::{Connection, OpenFlags};
use std::{
    io,
    path::Path,
    time::{Duration, Instant},
};

fn check(subject: impl Into<String>, code: &str, status: CheckStatus) -> Check {
    Check {
        subject: subject.into(),
        code: code.into(),
        status,
    }
}

fn check_sqlite_ok(path: &Path) -> Result<bool, io::Error> {
    storage::check_ancestry(path)?;
    if !path.is_file() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "missing"));
    }
    let normalized = path
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .replace('\\', "/");
    let encoded = normalized.replace('%', "%25").replace('#', "%23").replace('?', "%3F");
    let uri = if encoded.starts_with('/') {
        format!("file:{encoded}?mode=ro&immutable=1")
    } else {
        format!("file:/{encoded}?mode=ro&immutable=1")
    };
    let flags =
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(&uri, flags)
        .map_err(|e| io::Error::other(e.to_string()))?;
    let res: String = conn
        .query_row("PRAGMA quick_check", [], |r| r.get(0))
        .map_err(|e| io::Error::other(e.to_string()))?;
    Ok(res == "ok")
}

pub fn run(snapshot: &SupportSnapshot) -> RecheckReport {
    let started = Instant::now();
    let mut report = RecheckReport {
        checked_at: Utc::now().to_rfc3339(),
        checks: vec![],
        omitted_sessions: snapshot.omitted_sessions,
    };
    if snapshot.transaction_status != Some(RecoveryStatus::Committed) {
        report.checks.push(check(
            "transaction",
            "transaction_not_committed",
            CheckStatus::Unknown,
        ));
    } else {
        for (i, path) in snapshot.project_paths.iter().take(MAX_SESSIONS).enumerate() {
            let (code, status) =
                match storage::check_ancestry(path).and_then(|_| std::fs::metadata(path)) {
                    Ok(meta) if meta.is_dir() => ("project_exists", CheckStatus::Pass),
                    Ok(_) => ("project_not_directory", CheckStatus::Fail),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        ("project_missing", CheckStatus::Fail)
                    }
                    Err(_) => ("path_unavailable", CheckStatus::Unknown),
                };
            report
                .checks
                .push(check(format!("project-{}", i + 1), code, status));
        }
        if snapshot.sessions.is_empty() {
            report.checks.push(check(
                "sessions",
                "mapping_unavailable",
                CheckStatus::Unknown,
            ));
        }
        for (i, session) in snapshot.sessions.iter().take(MAX_SESSIONS).enumerate() {
            if started.elapsed() > Duration::from_secs(10) {
                report
                    .checks
                    .push(check("sessions", "time_limit", CheckStatus::Unknown));
                break;
            }
            let (code, status) = match check_sqlite_ok(&session.path) {
                Ok(true) => ("session_header_valid", CheckStatus::Pass),
                Ok(false) => ("session_header_unknown", CheckStatus::Fail),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    ("session_missing", CheckStatus::Fail)
                }
                Err(_) => ("session_unavailable", CheckStatus::Unknown),
            };
            report
                .checks
                .push(check(format!("conversation-{}", i + 1), code, status));
        }
        if let Some(sdb) = &snapshot.index_path {
            let (code, status) = match check_sqlite_ok(sdb) {
                Ok(true) => ("index_entry_valid", CheckStatus::Pass),
                Ok(false) => ("index_path_mismatch", CheckStatus::Fail),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    ("index_entry_missing", CheckStatus::Fail)
                }
                Err(_) => ("index_unavailable_or_changed", CheckStatus::Unknown),
            };
            report.checks.push(check("summaries_db", code, status));
        } else {
            report
                .checks
                .push(check("summaries_db", "index_not_available", CheckStatus::Unknown));
        }
    }
    report.checks.push(check(
        "Antigravity",
        "conversation_not_verified",
        CheckStatus::Unknown,
    ));
    if snapshot.omitted_sessions > 0 {
        report
            .checks
            .push(check("sessions", "coverage_limited", CheckStatus::Unknown));
    }
    if snapshot.projects_truncated {
        report.checks.push(check(
            "projects",
            "project_coverage_limited",
            CheckStatus::Unknown,
        ));
    }
    report
}
