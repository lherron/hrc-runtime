//! Scheduled duties independent of the lake mark and runtime prune window.
use super::*;
use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags, params};
use std::collections::BTreeSet;

pub const PACE: Duration = Duration::from_millis(250);
pub const MAX_WRITE_HOLD: Duration = Duration::from_millis(500);
pub const MAX_DUTY_CYCLE: f64 = 0.25;
pub const VACUUM_PAGES: usize = 20_000;
pub const VACUUM_CHUNK: usize = 100;
const BACKUP_DAYS: i64 = 7;
const IMAGE_DAYS: i64 = 7;
const BUNDLE_DAYS: i64 = 14;
const BUNDLE_KEEP: usize = 3;
const ORPHAN_GRACE_MS: i64 = 5000;

pub struct Budget {
    deadline: DateTime<Local>,
    started: Instant,
    max_hold: Duration,
    rows: BTreeMap<String, usize>,
    pages: usize,
    backups: usize,
    images: usize,
    checkpointed: bool,
    bundles: Value,
    errors: Vec<String>,
    stop: &'static str,
}
impl Budget {
    fn check(&self) -> Result<()> {
        anyhow::ensure!(Local::now() < self.deadline, "deadline");
        Ok(())
    }
    async fn pause(&self, hold: Duration) {
        let pause = PACE.max(hold.mul_f64(1. / MAX_DUTY_CYCLE - 1.));
        let left = (self.deadline - Local::now()).to_std().unwrap_or_default();
        tokio::time::sleep(pause.min(left)).await;
    }
    async fn write<T>(
        &mut self,
        s: &Server,
        action: impl FnOnce(&hrc_store::Store) -> Result<T>,
    ) -> Result<T> {
        self.check()?;
        let _write = s.owner_writes.enter().context("shutdown")?;
        let (result, held) = {
            s.write(|store| {
                // Recheck after waiting for the owner mutex, before taking SQLite's writer.
                self.check()?;
                let left = (self.deadline - Local::now()).to_std().unwrap_or_default();
                let started = Instant::now();
                let result = store.retention_step(MAX_WRITE_HOLD.min(left), action);
                Ok::<_, anyhow::Error>((result, started.elapsed()))
            })?
        };
        drop(_write);
        self.max_hold = self.max_hold.max(held);
        self.pause(held).await;
        result
    }
    fn failed(&mut self, error: anyhow::Error) {
        self.stop = if Local::now() >= self.deadline {
            "deadline"
        } else {
            "error"
        };
        self.errors.push(error.to_string());
    }
}

fn migrations(db: &Connection) -> Result<BTreeSet<String>> {
    let ids = db
        .prepare("SELECT id FROM hrc_migrations")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<BTreeSet<String>>>()?;
    anyhow::ensure!(!ids.is_empty(), "empty migration ledger");
    Ok(ids)
}
fn backup_stamp(name: &str) -> Option<i64> {
    let part = name
        .strip_prefix("pre-activate-")?
        .strip_suffix(".sqlite")?;
    let (stamp, pid) = part.split_once('-')?;
    if pid.is_empty() || !pid.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    if stamp.len() != 16
        || stamp.as_bytes()[8] != b'T'
        || stamp.as_bytes()[15] != b'Z'
        || !stamp
            .bytes()
            .enumerate()
            .all(|(i, c)| i == 8 || i == 15 || c.is_ascii_digit())
    {
        return None;
    }
    // Date.parse accepts days up to 31 and normalizes February/short months,
    // and accepts 24:00:00. Preserve that Bun filename-age behavior exactly.
    let day: i64 = stamp[6..8].parse().ok()?;
    let hour: i64 = stamp[9..11].parse().ok()?;
    let minute: i64 = stamp[11..13].parse().ok()?;
    let second: i64 = stamp[13..15].parse().ok()?;
    if !(1..=31).contains(&day)
        || !(0..=24).contains(&hour)
        || minute > 59
        || second > 59
        || (hour == 24 && (minute != 0 || second != 0))
    {
        return None;
    }
    let first = format!("{}-{}-01T00:00:00Z", &stamp[..4], &stamp[4..6]);
    let ms = hrc_common::js::parse_date(&first);
    ms.is_finite().then_some(
        ms as i64 + (day - 1) * 86_400_000 + hour * 3_600_000 + minute * 60_000 + second * 1000,
    )
}
fn modified_ms(meta: &std::fs::Metadata) -> Result<i64> {
    Ok(meta
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis() as i64)
}
fn age_backups(s: &Server, b: &mut Budget, now: i64) -> Result<()> {
    let dir = s.state.join("backups");
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let ours = migrations(&s.read()?.sqlite);
    for entry in entries {
        b.check()?;
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(stamp) = backup_stamp(&name) else {
            continue;
        };
        let meta = std::fs::symlink_metadata(entry.path())?;
        if !meta.is_file() || now - stamp.max(modified_ms(&meta)?) < BACKUP_DAYS * 86_400_000 {
            continue;
        }
        let Ok(ours) = &ours else { continue };
        // Immutable avoids WAL/shm side effects on a backup copied from a WAL store.
        let uri = format!(
            "{}?immutable=1",
            reqwest::Url::from_file_path(entry.path())
                .map_err(|_| anyhow::anyhow!("backup path"))?
        );
        let backup = Connection::open_with_flags(
            uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )
        .map_err(anyhow::Error::from)
        .and_then(|db| migrations(&db));
        let Ok(backup) = backup else { continue };
        if ours.len() <= backup.len() || !backup.is_subset(ours) {
            continue;
        }
        b.check()?;
        std::fs::remove_file(entry.path())?;
        b.backups += 1;
        for suffix in ["-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", entry.path().display()));
        }
    }
    Ok(())
}

fn is_managed_image_name(name: &str) -> bool {
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    matches!(ext, "png" | "jpg" | "gif" | "webp")
        && stem.len() == 36
        && uuid::Uuid::try_parse(stem)
            .is_ok_and(|u| u.hyphenated().to_string().eq_ignore_ascii_case(stem))
}

fn age_images_in(
    dir: &Path,
    now: i64,
    removed: &mut usize,
    check: impl Fn() -> Result<()>,
) -> Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    for entry in entries {
        check()?;
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_managed_image_name(&name) {
            continue;
        }
        let meta = match std::fs::symlink_metadata(entry.path()) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        if !meta.is_file() || now - modified_ms(&meta)? <= IMAGE_DAYS * 86_400_000 {
            continue;
        }
        check()?;
        match std::fs::remove_file(entry.path()) {
            Ok(()) => *removed += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

fn age_images(s: &Server, b: &mut Budget, now: i64) -> Result<()> {
    let deadline = b.deadline;
    age_images_in(&s.runtime.join("images"), now, &mut b.images, || {
        anyhow::ensure!(Local::now() < deadline, "deadline");
        Ok(())
    })
}

async fn tables(s: &Server, b: &mut Budget, now: i64) -> Result<()> {
    for &table in hrc_store::Store::retention_tables() {
        b.rows.insert(table.into(), 0);
        let days = if table == "runtime_buffers" { 1 } else { 14 };
        let cutoff = DateTime::from_timestamp_millis(now - days * 86_400_000)
            .unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let mut size = 250;
        loop {
            b.check()?;
            let keys = {
                // The bounded SELECT owns its SQLite read snapshot. The
                // connection is mutable only to install its progress handler.
                let mut reader = s.open_reader()?;
                let left = (b.deadline - Local::now()).to_std().unwrap_or_default();
                reader.retention_candidates(table, &cutoff, size, left)?
            };
            if keys.is_empty() {
                break;
            }
            let start = Instant::now();
            match b
                .write(s, |store| store.retention_delete(table, &cutoff, &keys))
                .await
            {
                Ok(n) => *b.rows.get_mut(table).unwrap() += n,
                Err(e) => {
                    // Interrupted SQL rolls back. Retry smaller; a single-row failure ends this phase.
                    if size == 1 || Local::now() >= b.deadline {
                        return Err(e);
                    }
                    size = (size / 2).max(1);
                    continue;
                }
            }
            // Includes the duty pause: ramp conservatively rather than probe a huge first write.
            if start.elapsed() < Duration::from_millis(350) {
                size = (size * 3 / 2).min(10_000);
            }
        }
    }
    Ok(())
}

/// Remove a tree between deadline checks, without following symlink directories.
fn remove_tree(path: &Path, b: &Budget) -> Result<()> {
    b.check()?;
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    if meta.is_dir() {
        for entry in std::fs::read_dir(path)? {
            remove_tree(&entry?.path(), b)?;
        }
        b.check()?;
        std::fs::remove_dir(path)?;
    } else {
        std::fs::remove_file(path)?;
    }
    Ok(())
}
async fn bundles(s: &Server, b: &mut Budget, now: i64) -> Result<()> {
    let trips = s.read()?.retention_bundle_trips()?;
    let mut counts = BTreeMap::new();
    let mut linked = BTreeSet::new();
    let mut referenced = BTreeSet::new();
    let mut doomed = Vec::new();
    let mut report = json!({"scanned":trips.len(),"overKeepLimit":0,"expired":0,"orphanDirs":0,"deletedDirs":0,"deletedArtifactRows":0,"errors":[]});
    for trip in &trips {
        b.check()?;
        let key = (
            trip["runtime_id"].as_str().unwrap_or(""),
            trip["generation"].as_i64().unwrap_or(0),
        );
        let index = counts.entry(key).or_insert(0usize);
        let over = *index >= BUNDLE_KEEP;
        *index += 1;
        let expired = hrc_common::js::parse_date(
            trip["first_turn_missing_tripped_at"].as_str().unwrap_or(""),
        ) < (now - BUNDLE_DAYS * 86_400_000) as f64;
        let dir = trip["bundle_dir"].as_str().unwrap_or("").to_owned();
        if !trip["diagnostics_event_seq"].is_null() {
            linked.insert(dir.clone());
        }
        if over || expired {
            let field = if over { "overKeepLimit" } else { "expired" };
            report[field] = (report[field].as_u64().unwrap() + 1).into();
            doomed.push(trip);
        } else {
            referenced.insert(dir);
        }
    }
    let stamp = DateTime::from_timestamp_millis(now)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    for trip in doomed {
        b.check()?;
        let dir = Path::new(trip["bundle_dir"].as_str().context("bundle path")?);
        if let Err(e) = remove_tree(dir, b) {
            report["errors"]
                .as_array_mut()
                .unwrap()
                .push(e.to_string().into());
            continue;
        }
        report["deletedDirs"] = (report["deletedDirs"].as_u64().unwrap() + 1).into();
        // Directories are named by the immutable trip sequence. Fence both
        // pointers so cleanup cannot clear a later trip or a different path.
        let removed = b.write(s, |store| {
            let path = trip["bundle_dir"].as_str();
            let seq = trip["trip_event_seq"].as_i64();
            let n = store.sqlite.execute(
                "DELETE FROM runtime_artifacts WHERE artifact_id=? AND artifact_path=?",
                params![format!("first-turn-missing-{}", trip["trip_event_seq"]), path],
            )?;
            store.sqlite.execute(
                "UPDATE runtime_first_turn_watch SET bundle_dir=NULL,updated_at=? WHERE runtime_id=? AND generation=? AND trip_event_seq=? AND bundle_dir=?",
                params![stamp, trip["runtime_id"].as_str(), trip["generation"].as_i64(), seq, path],
            )?;
            Ok(n)
        }).await?;
        report["deletedArtifactRows"] =
            (report["deletedArtifactRows"].as_u64().unwrap() + removed as u64).into();
    }
    if let Ok(runtimes) = std::fs::read_dir(s.runtime.join("artifacts")) {
        for runtime in runtimes {
            b.check()?;
            let Ok(entries) = std::fs::read_dir(runtime?.path().join("first-turn-missing")) else {
                continue;
            };
            for entry in entries {
                b.check()?;
                let path = entry?.path();
                let name = path.to_string_lossy().into_owned();
                if linked.contains(&name) || referenced.contains(&name) {
                    continue;
                }
                if !std::fs::metadata(&path)
                    .ok()
                    .and_then(|m| modified_ms(&m).ok())
                    .is_some_and(|m| now - m > ORPHAN_GRACE_MS)
                {
                    continue;
                }
                let published: bool = s.read()?.sqlite.query_row(
                    "SELECT EXISTS(SELECT 1 FROM runtime_first_turn_watch WHERE bundle_dir=?1)
                         OR EXISTS(SELECT 1 FROM runtime_artifacts WHERE artifact_kind='first-turn-missing-bundle' AND artifact_path=?1)",
                    [&name],
                    |r| r.get(0),
                )?;
                if published {
                    continue;
                }
                report["orphanDirs"] = (report["orphanDirs"].as_u64().unwrap() + 1).into();
                match remove_tree(&path, b) {
                    Ok(()) => {
                        report["deletedDirs"] = (report["deletedDirs"].as_u64().unwrap() + 1).into()
                    }
                    Err(e) => report["errors"]
                        .as_array_mut()
                        .unwrap()
                        .push(e.to_string().into()),
                }
            }
        }
    }
    let artifacts = s.read()?.sqlite.prepare("SELECT artifact_id,artifact_path FROM runtime_artifacts WHERE artifact_kind='first-turn-missing-bundle'")?
        .query_map([], |r| Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, path) in artifacts {
        b.check()?;
        let Some(path) = path else { continue };
        if std::fs::metadata(&path).is_ok() {
            continue;
        }
        let n = b
            .write(s, |store| {
                if std::fs::metadata(&path).is_ok() {
                    return Ok(0);
                }
                Ok(store.sqlite.execute(
                    "DELETE FROM runtime_artifacts WHERE artifact_id=? AND artifact_path=?",
                    params![id, path],
                )?)
            })
            .await?;
        report["deletedArtifactRows"] =
            (report["deletedArtifactRows"].as_u64().unwrap() + n as u64).into();
    }
    b.bundles = report;
    Ok(())
}

pub async fn before(s: &Server, deadline: DateTime<Local>) -> Budget {
    let mut b = Budget {
        deadline,
        started: Instant::now(),
        max_hold: Duration::ZERO,
        rows: hrc_store::Store::retention_tables()
            .iter()
            .map(|t| ((*t).to_owned(), 0))
            .collect(),
        pages: 0,
        backups: 0,
        images: 0,
        checkpointed: false,
        bundles: Value::Null,
        errors: Vec::new(),
        stop: "complete",
    };
    let now = chrono::Utc::now().timestamp_millis();
    if let Err(e) = age_backups(s, &mut b, now) {
        b.failed(e);
    }
    if let Err(e) = age_images(s, &mut b, now) {
        b.failed(e);
    }
    // The Bun retention operation refused all row and bundle aging when the
    // pointer map was absent. Backups and images precede that prerequisite.
    let mode = s.read().and_then(|db| db.retention_auto_vacuum());
    match mode {
        Ok(2) => {}
        Ok(mode) => {
            b.failed(anyhow::anyhow!(
                "auto_vacuum mode {mode} must be INCREMENTAL"
            ));
            return b;
        }
        Err(e) => {
            b.failed(e);
            return b;
        }
    }
    if let Err(e) = tables(s, &mut b, now).await {
        b.failed(e);
    }
    if let Err(e) = bundles(s, &mut b, now).await {
        b.failed(e);
    }
    b
}
pub async fn after(s: &Shared, mut b: Budget) {
    let vacuum = async {
        anyhow::ensure!(
            s.read()?.retention_auto_vacuum()? == 2,
            "auto_vacuum must be INCREMENTAL"
        );
        b.check()?;
        crate::server::checkpoint::nightly(s, b.deadline).await?;
        b.checkpointed = true;
        while b.pages < VACUUM_PAGES {
            let requested = VACUUM_CHUNK.min(VACUUM_PAGES - b.pages);
            let n = b
                .write(s, |store| store.retention_vacuum(requested))
                .await?;
            b.pages += n;
            if n == 0 {
                break;
            }
        }
        Ok(())
    }
    .await;
    if let Err(e) = vacuum {
        b.failed(e);
    }
    stderr_json(
        "info",
        "maintenance",
        "retention.report",
        json!({"rowsDeleted":b.rows,"backupsRemoved":b.backups,"imagesRemoved":b.images,"pagesReturned":b.pages,"checkpointed":b.checkpointed,"firstTurnBundles":b.bundles,"maxWriteHoldMs":b.max_hold.as_secs_f64()*1000.,"elapsedMs":b.started.elapsed().as_millis() as u64,"stopReason":b.stop,"errors":b.errors,"deadline":b.deadline.to_rfc3339()}),
    );
}

#[cfg(test)]
mod image_retention_tests {
    use super::*;

    #[test]
    fn managed_image_name_matches_uuid_and_four_extensions_only() {
        let id = uuid::Uuid::new_v4();
        for ext in ["png", "jpg", "gif", "webp"] {
            assert!(is_managed_image_name(&format!("{id}.{ext}")), "{ext}");
        }
        for bad in [
            "notes.png",
            "README.md",
            &format!("{id}.pdf"),
            &format!("{id}.jpeg"),
            &format!("{id}.png.tmp"),
            &format!("{}.png", id.simple()),
            &format!("{{{id}}}.png"),
            &format!("{id}"),
        ] {
            assert!(!is_managed_image_name(bad), "{bad}");
        }
    }

    #[test]
    fn age_images_removes_only_expired_regular_uuid_files() {
        let dir = std::env::temp_dir().join(format!("hrc-img-ret-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let old_id = format!("{}.png", uuid::Uuid::new_v4());
        let young_id = format!("{}.webp", uuid::Uuid::new_v4());
        let foreign = "foreign.png";
        let wrong_ext = format!("{}.pdf", uuid::Uuid::new_v4());
        let subdir = format!("{}.jpg", uuid::Uuid::new_v4());
        for name in [&old_id, &young_id, foreign, &wrong_ext] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        std::fs::create_dir(dir.join(&subdir)).unwrap();
        #[cfg(unix)]
        let link = format!("{}.gif", uuid::Uuid::new_v4());
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join(&young_id), dir.join(&link)).unwrap();

        let now = chrono::Utc::now().timestamp_millis();
        // `old_id`, `foreign`, `wrong_ext`, `subdir` are aged > 7 days by passing
        // a simulated `now` 8 days in the future for the first pass, then verifying
        // a 6-day future keeps `young_id`.
        let mut removed = 0;
        age_images_in(&dir, now + 6 * 86_400_000, &mut removed, || Ok(())).unwrap();
        assert_eq!(removed, 0);
        assert!(dir.join(&old_id).exists());
        assert!(dir.join(&young_id).exists());

        // Set `old_id`, `foreign`, `wrong_ext` mtimes to 8 days ago; `young_id` to 6 days ago.
        let eight_days_ago = std::time::SystemTime::now() - Duration::from_secs(8 * 86_400);
        let six_days_ago = std::time::SystemTime::now() - Duration::from_secs(6 * 86_400);
        for name in [&old_id, foreign, &wrong_ext] {
            std::fs::File::options()
                .write(true)
                .open(dir.join(name))
                .unwrap()
                .set_modified(eight_days_ago)
                .unwrap();
        }
        std::fs::File::options()
            .write(true)
            .open(dir.join(&young_id))
            .unwrap()
            .set_modified(six_days_ago)
            .unwrap();

        age_images_in(&dir, now, &mut removed, || Ok(())).unwrap();
        assert_eq!(removed, 1);
        assert!(!dir.join(&old_id).exists());
        assert!(dir.join(&young_id).exists());
        assert!(dir.join(foreign).exists());
        assert!(dir.join(&wrong_ext).exists());
        assert!(dir.join(&subdir).is_dir());
        #[cfg(unix)]
        assert!(std::fs::symlink_metadata(dir.join(&link)).is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
