//! Local kernel locking, atomic snapshots and SQLite-only backups.
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path};
use std::time::Duration;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
pub struct InstanceLock {
    _file: File,
}
impl InstanceLock {
    pub fn acquire(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        file.try_lock()?;
        Ok(Self { _file: file })
    }
}
pub fn atomic_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let parent = path.parent().ok_or("snapshot parent required")?;
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos();
    let temporary = parent.join(format!(".snapshot-{}-{nonce}.tmp", std::process::id()));
    let mut temp = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    serde_json::to_writer(&mut temp, value)?;
    temp.flush()?;
    temp.sync_all()?;
    drop(temp);
    fs::rename(&temporary, path)?;
    Ok(())
}
pub fn digest(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 65536];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}
pub fn check_database(path: &Path) -> Result<()> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut query = db.prepare("PRAGMA integrity_check")?;
    let rows = query
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if rows != ["ok"] {
        return Err("SQLite integrity check failed".into());
    }
    Ok(())
}
fn snapshot(source: &Path, target: &Path) -> Result<()> {
    if fs::symlink_metadata(source)?.file_type().is_symlink() {
        return Err("symlink database rejected".into());
    }
    let input = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut output = Connection::open(target)?;
    {
        let job = rusqlite::backup::Backup::new(&input, &mut output)?;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if job.step(256)? == rusqlite::backup::StepResult::Done {
                break;
            }
            if std::time::Instant::now() >= deadline {
                return Err("SQLite backup deadline exceeded".into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    drop(output);
    check_database(target)
}

/// Daily online backup, keeping only the latest and previous successful snapshots.
/// The caller already owns the service lock; SQLite's backup API permits live readers/writers.
pub fn backup_if_due(source: &Path, root: &Path, now_ms: i64) -> Result<bool> {
    let latest = root.join("latest.sqlite3");
    let previous = root.join("previous.sqlite3");
    let pending = root.join("pending.sqlite3");
    if let Ok(metadata) = fs::metadata(&latest) {
        let modified = metadata
            .modified()?
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis();
        let age = i128::from(now_ms) - modified as i128;
        if (0..86400000).contains(&age) {
            return Ok(false);
        }
    }
    fs::create_dir_all(root)?;
    for path in [&latest, &previous, &pending] {
        if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err("symlink backup rejected".into());
        }
    }
    snapshot(source, &pending)?;
    OpenOptions::new().write(true).open(&pending)?.sync_all()?;
    if latest.exists() {
        fs::rename(&latest, &previous)?;
    }
    fs::rename(&pending, &latest)?;
    Ok(true)
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema: u32,
    databases: BTreeMap<String, String>,
}
pub fn backup(root: &Path, destination: &Path) -> Result<()> {
    let root = root.canonicalize()?;
    let parent = destination
        .parent()
        .ok_or("backup parent required")?
        .canonicalize()?;
    let destination = parent.join(destination.file_name().ok_or("backup name required")?);
    if destination.starts_with(&root) {
        return Err("backup must be outside state directory".into());
    }
    let _lock = InstanceLock::acquire(&root.join("service.lock"))?;
    fs::create_dir(&destination)?;
    let mut databases = BTreeMap::new();
    for entry in fs::read_dir(root.join("data"))? {
        let source = entry?.path();
        if source.extension().and_then(|s| s.to_str()) != Some("sqlite3") {
            continue;
        }
        let name = source
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or("invalid database name")?
            .to_owned();
        let target = destination.join(&name);
        snapshot(&source, &target)?;
        databases.insert(name, digest(&target)?);
    }
    if databases.is_empty() {
        return Err("no managed databases".into());
    }
    atomic_json(
        &destination.join("manifest.json"),
        &Manifest {
            schema: 1,
            databases,
        },
    )
}
pub fn restore(snapshot_dir: &Path, root: &Path) -> Result<()> {
    let manifest: Manifest =
        serde_json::from_reader(File::open(snapshot_dir.join("manifest.json"))?)?;
    if manifest.schema != 1 || manifest.databases.is_empty() {
        return Err("invalid backup manifest".into());
    }
    for (name, sha) in &manifest.databases {
        let mut parts = Path::new(name).components();
        if !matches!(parts.next(), Some(Component::Normal(_)))
            || parts.next().is_some()
            || !name.ends_with(".sqlite3")
        {
            return Err("invalid database filename".into());
        }
        let source = snapshot_dir.join(name);
        if fs::symlink_metadata(&source)?.file_type().is_symlink() || digest(&source)? != *sha {
            return Err("backup digest mismatch".into());
        }
        check_database(&source)?;
    }
    let _lock = InstanceLock::acquire(&root.join("service.lock"))?;
    let data = root.join("data");
    if data.exists() && fs::read_dir(&data)?.next().is_some() {
        return Err("restore requires empty data directory".into());
    }
    fs::create_dir_all(&data)?;
    for name in manifest.databases.keys() {
        fs::copy(snapshot_dir.join(name), data.join(name))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn locking_atomic_replace_and_verified_restore() {
        struct TestArea(std::path::PathBuf);
        impl TestArea {
            fn path(&self) -> &Path {
                &self.0
            }
        }
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let area = TestArea(
            std::env::temp_dir().join(format!("cmm-operations-{}-{nonce}", std::process::id())),
        );
        fs::create_dir(&area.0).unwrap();
        let root = area.path().join("state");
        fs::create_dir_all(root.join("data")).unwrap();
        let lock = InstanceLock::acquire(&root.join("service.lock")).unwrap();
        assert!(InstanceLock::acquire(&root.join("service.lock")).is_err());
        drop(lock);
        let path = root.join("health.json");
        atomic_json(&path, &serde_json::json!({"n":1})).unwrap();
        atomic_json(&path, &serde_json::json!({"n":2})).unwrap();
        assert_eq!(
            serde_json::from_reader::<_, serde_json::Value>(File::open(path).unwrap()).unwrap()["n"],
            2
        );
        let db = Connection::open(root.join("data/bot-b.sqlite3")).unwrap();
        db.execute_batch("CREATE TABLE value(n INTEGER); INSERT INTO value VALUES(42);")
            .unwrap();
        drop(db);
        let dest = area.path().join("snapshot");
        let online = area.path().join("online");
        let now = crate::public_api::now_ms();
        assert!(backup_if_due(&root.join("data/bot-b.sqlite3"), &online, now).unwrap());
        assert!(
            !backup_if_due(
                &root.join("data/bot-b.sqlite3"),
                &online,
                crate::public_api::now_ms()
            )
            .unwrap()
        );
        assert!(backup_if_due(&root.join("data/bot-b.sqlite3"), &online, now + 172800000).unwrap());
        check_database(&online.join("latest.sqlite3")).unwrap();
        check_database(&online.join("previous.sqlite3")).unwrap();
        backup(&root, &dest).unwrap();
        let recovered = area.path().join("recovered");
        restore(&dest, &recovered).unwrap();
        assert!(restore(&dest, &recovered).is_err());
        check_database(&recovered.join("data/bot-b.sqlite3")).unwrap();
        fs::write(dest.join("bot-b.sqlite3"), b"corrupted").unwrap();
        assert!(restore(&dest, &area.path().join("invalid")).is_err());
    }
}
