//! Writes the durable Claude qualification ledger after a passing live
//! qualification run. The file is a JSON array of `QualificationRecord`,
//! the shape consumers load through
//! `ClaudeSupportMatrix::load_qualification_file` (OneMind reads it from
//! app-data `claude-qualification.json`).

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use agentkit_claude::discovery::{ClaudeSupportMatrix, QualificationRecord};

/// Ledger profile for the Coding launch profile: the `camelCase` wire form
/// of `NativeProfile::Coding`.
pub const CODING_PROFILE: &str = "coding";

/// Current time as RFC 3339 UTC. The recorder supplies the timestamp, never
/// the driver.
pub fn now_rfc3339() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after 1970")
        .as_secs();
    format_utc(i64::try_from(secs).expect("seconds fit i64"))
}

/// Unix seconds to `YYYY-MM-DDTHH:MM:SSZ` (Hinnant's civil-from-days).
fn format_utc(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3_600,
        rem % 3_600 / 60,
        rem % 60
    )
}

/// Appends `record` to the ledger at `path`, creating it if absent. The new
/// document must load through the supported loader before it replaces the
/// file, and the replacement is a rename, so a reader never sees half a file.
pub fn append(path: &Path, record: QualificationRecord) -> Result<(), String> {
    let mut records: Vec<QualificationRecord> = match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|error| format!("existing ledger {} is malformed: {error}", path.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    // The loader skips a record it refuses instead of failing, so admit the
    // new one on its own first: 0 means invalid or not newer than one
    // already recorded for its key.
    if ClaudeSupportMatrix::load_qualification_records(std::slice::from_ref(&record)) != 1 {
        return Err(format!(
            "the loader did not admit the record for {} {} {} at {:?}",
            record.version, record.os, record.profile, record.qualified_at
        ));
    }
    records.push(record);
    let text = serde_json::to_string_pretty(&records).map_err(|error| error.to_string())?;
    ClaudeSupportMatrix::load_qualification_json(&text)
        .map_err(|refusal| format!("{}: {}", refusal.code, refusal.message))?;
    let staging = path.with_extension("json.tmp");
    std::fs::write(&staging, text + "\n")
        .map_err(|error| format!("cannot write {}: {error}", staging.display()))?;
    std::fs::rename(&staging, path)
        .map_err(|error| format!("cannot replace {}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(version: &str, at: &str) -> QualificationRecord {
        QualificationRecord {
            version: version.into(),
            os: std::env::consts::OS.into(),
            profile: CODING_PROFILE.into(),
            qualified_at: at.into(),
            source: "test:ledger-writer".into(),
        }
    }

    #[test]
    fn formats_utc_instants() {
        for (secs, text) in [
            (0, "1970-01-01T00:00:00Z"),
            (951_782_400, "2000-02-29T00:00:00Z"),
            (1_796_601_599, "2026-12-06T23:59:59Z"),
            (1_798_761_599, "2026-12-31T23:59:59Z"),
            (-1, "1969-12-31T23:59:59Z"),
        ] {
            assert_eq!(format_utc(secs), text);
        }
        assert_eq!(now_rfc3339().len(), 20);
    }

    #[test]
    fn appends_and_keeps_earlier_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claude-qualification.json");
        append(&path, record("9.9.901", "2026-12-01T00:00:00Z")).unwrap();
        append(&path, record("9.9.902", &now_rfc3339())).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let records: Vec<QualificationRecord> = serde_json::from_str(&text).unwrap();
        assert_eq!(
            records
                .iter()
                .map(|r| r.version.as_str())
                .collect::<Vec<_>>(),
            ["9.9.901", "9.9.902"]
        );
        let evidence = ClaudeSupportMatrix::recorded_qualification_for(
            "9.9.902",
            std::env::consts::OS,
            CODING_PROFILE,
        )
        .expect("the written record loads");
        assert_eq!(evidence.profile, CODING_PROFILE);
        assert!(!dir.path().join("claude-qualification.json.tmp").exists());
    }

    #[test]
    fn refuses_a_record_the_loader_would_not_admit_and_leaves_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claude-qualification.json");
        append(&path, record("9.9.903", "2026-12-01T00:00:00Z")).unwrap();
        let before = std::fs::read_to_string(&path).unwrap();
        let error = append(&path, record("9.9.904", "yesterday")).unwrap_err();
        assert!(error.contains("did not admit"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }

    #[test]
    fn refuses_to_extend_a_corrupt_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claude-qualification.json");
        std::fs::write(&path, "{not json").unwrap();
        assert!(append(&path, record("9.9.905", "2026-12-01T00:00:00Z")).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{not json");
    }
}
