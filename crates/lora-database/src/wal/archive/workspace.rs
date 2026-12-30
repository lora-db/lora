use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use web_time::{SystemTime, UNIX_EPOCH};

use lora_wal::WalError;

use super::format::{
    extract_archive, stored_snapshot, SNAPSHOT_FILE_NAME, STAGED_SNAPSHOT_FILE_NAME,
};
use super::platform::{replace_file_atomic, sync_dir};

static ARCHIVE_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(super) fn make_work_dir(archive_path: &Path) -> PathBuf {
    archive_path.with_extension("loradb.wal")
}

/// [`prepare_work_dir`], and what `read` makes of the database's snapshot.
///
/// A container is copied into the work directory and synced there before
/// the open may rely on it. `read` does not wait for that: it gets the
/// snapshot where the container stores it, while another thread copies.
/// What it made is dropped if the copy fails, so a container that is
/// damaged anywhere is refused as before.
pub(super) fn prepare_and_read<T>(
    archive_path: &Path,
    work_dir: &Path,
    max_archive_bytes: u64,
    read: impl FnOnce(Option<io::Take<File>>) -> T,
) -> Result<T, WalError> {
    let prepare = || prepare_work_dir(archive_path, work_dir, max_archive_bytes);
    let extracts = !has_wal_files(work_dir)?
        && fs::metadata(archive_path).is_ok_and(|m| m.len() <= max_archive_bytes);
    if let Some(snapshot) = extracts.then(|| stored_snapshot(archive_path)).flatten() {
        return std::thread::scope(|scope| {
            let copy = std::thread::Builder::new()
                .name("lora-open".into())
                .spawn_scoped(scope, prepare);
            let Ok(copy) = copy else {
                prepare()?;
                return Ok(read(Some(snapshot)));
            };
            let made = read(Some(snapshot));
            match copy.join() {
                Ok(prepared) => prepared.map(|()| made),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        });
    }
    prepare()?;
    let snapshot = match File::open(work_dir.join(SNAPSHOT_FILE_NAME)) {
        Ok(file) => Some(file.take(u64::MAX)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    Ok(read(snapshot))
}

/// Make `work_dir` hold the database's WAL segments and, when it has one,
/// its snapshot as [`SNAPSHOT_FILE_NAME`].
pub(super) fn prepare_work_dir(
    archive_path: &Path,
    work_dir: &Path,
    max_archive_bytes: u64,
) -> Result<(), WalError> {
    if has_wal_files(work_dir)? {
        // A durable sidecar means the previous process stopped before the
        // final archive flush/cleanup completed. Trust it over the archive,
        // which may intentionally lag behind the live WAL for throughput.
        let _ = fs::remove_file(work_dir.join(STAGED_SNAPSHOT_FILE_NAME));
        if !work_dir.join(SNAPSHOT_FILE_NAME).exists() && archive_path.exists() {
            // Left by a version that held the snapshot in memory: take it
            // from the archive. The WAL in the sidecar is complete, so a
            // missing or unreadable snapshot only means a longer replay.
            let _ = extract_snapshot_into_work_dir(archive_path, work_dir);
        }
        return Ok(());
    }

    if work_dir.exists() {
        fs::remove_dir_all(work_dir)?;
    }

    if archive_path.exists() {
        let existing_len = fs::metadata(archive_path)?.len();
        if existing_len > max_archive_bytes {
            return Err(WalError::Malformed(format!(
                "database container {} is {} bytes, above configured limit {}",
                archive_path.display(),
                existing_len,
                max_archive_bytes
            )));
        }
        extract_archive_into_work_dir(archive_path, work_dir)
    } else {
        fs::create_dir_all(work_dir)?;
        Ok(())
    }
}

fn extract_archive_into_work_dir(archive_path: &Path, work_dir: &Path) -> Result<(), WalError> {
    let tmp_dir = make_extract_tmp_path(work_dir);
    let result = (|| {
        fs::create_dir_all(&tmp_dir)?;
        extract_archive(archive_path, &tmp_dir, true)?;
        sync_dir(&tmp_dir)?;
        fs::rename(&tmp_dir, work_dir)?;
        if let Some(parent) = work_dir.parent() {
            sync_dir(parent)?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&tmp_dir);
        let _ = fs::remove_dir_all(work_dir);
    }
    result
}

fn extract_snapshot_into_work_dir(archive_path: &Path, work_dir: &Path) -> Result<(), WalError> {
    let tmp_dir = make_extract_tmp_path(work_dir);
    let result = (|| {
        fs::create_dir_all(&tmp_dir)?;
        if extract_archive(archive_path, &tmp_dir, false)? {
            replace_file_atomic(
                &tmp_dir.join(SNAPSHOT_FILE_NAME),
                &work_dir.join(SNAPSHOT_FILE_NAME),
            )?;
            sync_dir(work_dir)?;
        }
        Ok(())
    })();
    let _ = fs::remove_dir_all(&tmp_dir);
    result
}

pub(super) fn make_archive_tmp_path(archive_path: &Path) -> PathBuf {
    let archive_name = archive_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("database.loradb");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sequence = ARCHIVE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    archive_path.with_file_name(format!(
        "{}.{}.{}.{}.tmp",
        sanitize_for_temp(archive_name),
        std::process::id(),
        nanos,
        sequence
    ))
}

fn make_extract_tmp_path(work_dir: &Path) -> PathBuf {
    make_work_dir_sibling(work_dir, "extract")
}

/// `<work dir name>.<kind>.<pid>.<nanos>.<sequence>` beside `work_dir`.
fn make_work_dir_sibling(work_dir: &Path, kind: &str) -> PathBuf {
    let dir_name = work_dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("database.loradb.wal");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sequence = ARCHIVE_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    work_dir.with_file_name(format!(
        "{}.{kind}.{}.{}.{}",
        sanitize_for_temp(dir_name),
        std::process::id(),
        nanos,
        sequence
    ))
}

/// Remove the work directory once the container holds everything in it.
///
/// [`prepare_work_dir`] trusts a work directory with WAL segments over the
/// container, so the directory must never be seen half deleted: it is
/// first renamed to a trash name the next open ignores and removes, and
/// only then deleted. A failure leaves the whole directory in place, which
/// the next open trusts again.
pub(super) fn remove_work_dir(work_dir: &Path) -> Result<(), WalError> {
    let trash = make_work_dir_sibling(work_dir, "trash");
    fs::rename(work_dir, &trash)?;
    if let Some(parent) = work_dir.parent() {
        sync_dir(parent)?;
    }
    fs::remove_dir_all(&trash)?;
    Ok(())
}

pub(super) fn cleanup_stale_temp_paths(archive_path: &Path) -> Result<(), WalError> {
    let parent = archive_path.parent().unwrap_or_else(|| Path::new("."));
    if !parent.exists() {
        return Ok(());
    }
    let archive_name = archive_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("database.loradb");
    let archive_tmp_prefix = format!("{}.", sanitize_for_temp(archive_name));
    let work_dir_name = sanitize_for_temp(
        make_work_dir(archive_path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("database.loradb.wal"),
    );
    let extract_tmp_prefix = format!("{work_dir_name}.extract.");
    let trash_prefix = format!("{work_dir_name}.trash.");

    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            continue;
        };
        let is_archive_tmp = is_generated_archive_tmp_name(file_name, &archive_tmp_prefix);
        let is_extract_tmp = is_generated_extract_tmp_name(file_name, &extract_tmp_prefix)
            || is_generated_extract_tmp_name(file_name, &trash_prefix);
        if !is_archive_tmp && !is_extract_tmp {
            continue;
        }

        let path = entry.path();
        if path.is_dir() {
            fs::remove_dir_all(path)?;
        } else {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

fn sanitize_for_temp(value: &str) -> String {
    value
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.') {
                b as char
            } else {
                '_'
            }
        })
        .collect()
}

fn is_generated_archive_tmp_name(file_name: &str, prefix: &str) -> bool {
    let Some(rest) = file_name.strip_prefix(prefix) else {
        return false;
    };
    let Some(rest) = rest.strip_suffix(".tmp") else {
        return false;
    };
    let mut parts = rest.split('.');
    matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(pid), Some(nanos), Some(sequence), None)
            if is_ascii_digits(pid) && is_ascii_digits(nanos) && is_ascii_digits(sequence)
    )
}

fn is_generated_extract_tmp_name(file_name: &str, prefix: &str) -> bool {
    let Some(rest) = file_name.strip_prefix(prefix) else {
        return false;
    };
    let mut parts = rest.split('.');
    matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(pid), Some(nanos), Some(sequence), None)
            if is_ascii_digits(pid) && is_ascii_digits(nanos) && is_ascii_digits(sequence)
    )
}

fn is_ascii_digits(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())
}

pub(super) fn sorted_wal_files(wal_dir: &Path) -> Result<Vec<PathBuf>, WalError> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(wal_dir)? {
        let path = entry?.path();
        if path.extension().and_then(|s| s.to_str()) == Some("wal") {
            entries.push(path);
        }
    }
    entries.sort();
    Ok(entries)
}

fn has_wal_files(wal_dir: &Path) -> Result<bool, WalError> {
    if !wal_dir.exists() {
        return Ok(false);
    }
    Ok(sorted_wal_files(wal_dir)?.into_iter().next().is_some())
}

#[cfg(test)]
mod tests {
    use super::super::format::write_archive_atomic;
    use super::*;

    /// A framed snapshot's first bytes, so the container stores it as is,
    /// or a columnar one's, so it is compressed.
    fn snapshot(format: u32) -> Vec<u8> {
        let mut bytes = lora_snapshot::DATABASE_SNAPSHOT_MAGIC.to_vec();
        bytes.extend_from_slice(&format.to_le_bytes());
        bytes.extend_from_slice(&b"records".repeat(5_000));
        bytes
    }

    struct Container {
        dir: PathBuf,
        archive: PathBuf,
        work: PathBuf,
    }

    impl Container {
        fn new(tag: &str, snapshot: Option<Vec<u8>>) -> Self {
            let dir = std::env::temp_dir().join(format!("lora-read-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            let source = dir.join("source");
            fs::create_dir_all(&source).unwrap();
            if let Some(snapshot) = snapshot {
                fs::write(source.join(SNAPSHOT_FILE_NAME), snapshot).unwrap();
            }
            fs::write(source.join("0000000001.wal"), b"segment".repeat(100)).unwrap();
            let archive = dir.join("app.loradb");
            write_archive_atomic(&source, &archive, u64::MAX).unwrap();
            let work = make_work_dir(&archive);
            Self { dir, archive, work }
        }

        fn read(&self, max: u64) -> Result<Option<Vec<u8>>, WalError> {
            prepare_and_read(&self.archive, &self.work, max, |snapshot| {
                snapshot.map(|mut file| {
                    let mut bytes = Vec::new();
                    file.read_to_end(&mut bytes).unwrap();
                    bytes
                })
            })
        }
    }

    impl Drop for Container {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn a_snapshot_is_read_however_the_container_stores_it() {
        for (tag, format, in_place) in [("framed", 3, true), ("columnar", 2, false)] {
            let bytes = snapshot(format);
            let container = Container::new(tag, Some(bytes.clone()));
            assert_eq!(stored_snapshot(&container.archive).is_some(), in_place);
            assert_eq!(container.read(u64::MAX).unwrap().unwrap(), bytes, "{tag}");
            // The work directory is complete, and a second open that finds
            // it, as after a crash, reads the snapshot there.
            assert_eq!(
                fs::read(container.work.join(SNAPSHOT_FILE_NAME)).unwrap(),
                bytes
            );
            fs::remove_file(&container.archive).unwrap();
            assert_eq!(container.read(u64::MAX).unwrap().unwrap(), bytes, "{tag}");
        }
        let none = Container::new("none", None);
        assert_eq!(none.read(u64::MAX).unwrap(), None);
    }

    /// The snapshot may be read before the rest of the container is: a
    /// container damaged after it is still refused, and leaves nothing.
    #[test]
    fn a_container_damaged_after_its_snapshot_is_refused() {
        let container = Container::new("damaged", Some(snapshot(3)));
        let whole = fs::read(&container.archive).unwrap();
        assert!(container.read(whole.len() as u64 - 1).is_err(), "too large");
        let mut flipped = whole.clone();
        let near_end = whole.len() - 40;
        flipped[near_end] ^= 1;
        for damaged in [&flipped[..], &whole[..whole.len() - 4]] {
            fs::write(&container.archive, damaged).unwrap();
            assert!(stored_snapshot(&container.archive).is_some());
            assert!(container.read(u64::MAX).is_err());
            assert!(!container.work.exists());
        }
    }
}
