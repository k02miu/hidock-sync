use std::{
    collections::HashSet,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{ensure, Context};
use md5::Md5;
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use crate::{
    model::{hex_digest, Part, Recording, Reservation},
    Result,
};

pub struct Queue {
    root: PathBuf,
    db: Connection,
    _lock: File,
}

pub(crate) struct Job {
    pub key: String,
    pub recording: Recording,
    pub plan: Option<Reservation>,
    pub audio: Progress,
    pub metadata: Progress,
}

pub(crate) struct Progress {
    pub session: Option<String>,
    pub complete: bool,
    pub retry_at: i64,
    pub attempts: u32,
}

impl Queue {
    /// Keep one worker per local state directory, including across processes.
    pub fn open(root: &Path) -> Result<Self> {
        create_private_directory(root)?;
        let root = root
            .canonicalize()
            .context("could not resolve the queue directory")?;
        let lock = open_private_file(&root.join("worker.lock"))?;
        lock.try_lock()
            .context("could not lock the local queue; another worker may be running")?;
        create_private_directory(&root.join("spool"))?;

        let database_path = root.join("queue.sqlite3");
        open_private_file(&database_path)?;
        let mut db = Connection::open(database_path)?;
        db.execute_batch(
            "PRAGMA synchronous = FULL;

             CREATE TABLE IF NOT EXISTS queue_owner (
                 singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                 account TEXT NOT NULL,
                 coordinator TEXT NOT NULL
             );

             CREATE TABLE IF NOT EXISTS jobs (
                 key TEXT PRIMARY KEY,
                 recording TEXT NOT NULL,
                 plan TEXT,
                 sidecar_payload BLOB,
                 audio_session TEXT,
                 audio_complete INTEGER NOT NULL DEFAULT 0 CHECK (audio_complete IN (0, 1)),
                 audio_retry_at INTEGER NOT NULL DEFAULT 0,
                 audio_attempts INTEGER NOT NULL DEFAULT 0,
                 metadata_session TEXT,
                 metadata_complete INTEGER NOT NULL DEFAULT 0 CHECK (metadata_complete IN (0, 1)),
                 metadata_retry_at INTEGER NOT NULL DEFAULT 0,
                 metadata_attempts INTEGER NOT NULL DEFAULT 0,
                 completed_at INTEGER
             );

             CREATE TABLE IF NOT EXISTS device_deletion_attempts (
                 key TEXT PRIMARY KEY,
                 started_at INTEGER NOT NULL
             );",
        )?;
        let has_completion_time: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('jobs') WHERE name = 'completed_at')",
            [],
            |row| row.get(0),
        )?;
        if !has_completion_time {
            let migration = db.transaction()?;
            migration.execute_batch(
                "ALTER TABLE jobs ADD COLUMN completed_at INTEGER;
                 UPDATE jobs SET completed_at = unixepoch('now')
                 WHERE audio_complete = 1 AND metadata_complete = 1;",
            )?;
            migration.commit()?;
        }
        Ok(Self {
            root,
            db,
            _lock: lock,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Publish a verified copy before making it visible to the queue.
    /// If a crash leaves just the copy, the next enqueue can adopt it.
    pub fn enqueue(&mut self, recording: &Recording, source: &Path) -> Result<String> {
        recording.validate()?;
        let key = recording.identity();
        if self.completed(&key)? {
            return Ok(key);
        }
        let destination = self.blob(&key);
        match existing_file(&destination)? {
            Some(existing) => verify_copy(existing, io::sink(), recording)?,
            None => {
                let spool = self.root.join("spool");
                let mut staged = NamedTempFile::new_in(&spool)?;
                ensure!(
                    fs::metadata(source)?.is_file(),
                    "local recording is not a regular file"
                );
                let source = File::open(source).context("could not open the local recording")?;
                ensure!(
                    source.metadata()?.is_file(),
                    "local recording is not a regular file"
                );
                verify_copy(source, staged.as_file_mut(), recording)?;
                staged.as_file().sync_all()?;
                if let Err(error) = staged.persist_noclobber(&destination) {
                    if error.error.kind() != io::ErrorKind::AlreadyExists {
                        return Err(error.error.into());
                    }
                    let existing = existing_file(&destination)?
                        .context("spooled recording vanished during publication")?;
                    verify_copy(existing, io::sink(), recording)?;
                }
                #[cfg(unix)]
                File::open(spool)?.sync_all()?;
            }
        }

        self.db.execute(
            "INSERT INTO jobs (key, recording) VALUES (?1, ?2)
             ON CONFLICT(key) DO NOTHING",
            params![key, serde_json::to_string(recording)?],
        )?;
        Ok(key)
    }

    /// A local job only belongs to the Drive account and coordinator it first used.
    pub fn bind(&mut self, account: &str, coordinator: &str) -> Result<()> {
        ensure!(
            !account.is_empty() && !coordinator.is_empty(),
            "queue binding is empty"
        );
        let tx = self.db.transaction()?;
        tx.execute(
            "INSERT INTO queue_owner (singleton, account, coordinator) VALUES (1, ?1, ?2)
             ON CONFLICT(singleton) DO NOTHING",
            params![account, coordinator],
        )?;
        let (stored_account, stored_coordinator): (String, String) = tx.query_row(
            "SELECT account, coordinator FROM queue_owner WHERE singleton = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        ensure!(
            account == stored_account && coordinator == stored_coordinator,
            "local queue belongs to a different Drive account or coordinator; use its original settings or a separate state directory"
        );
        tx.commit()?;
        Ok(())
    }

    /// Number of recordings with an unfinished Drive upload.
    pub fn pending_count(&self) -> Result<usize> {
        let count: i64 = self.db.query_row(
            "SELECT COUNT(*) FROM jobs WHERE audio_complete = 0 OR metadata_complete = 0",
            [],
            |row| row.get(0),
        )?;
        Ok(usize::try_from(count)?)
    }

    /// Whether Drive has completed both the recording and its sidecar.
    pub fn completed(&self, key: &str) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs
             WHERE key = ?1 AND audio_complete = 1 AND metadata_complete = 1)",
            [key],
            |row| row.get(0),
        )?)
    }

    /// Completed recordings old enough for local retention cleanup.
    pub fn expired(&self, cutoff: i64) -> Result<HashSet<String>> {
        let mut query = self.db.prepare(
            "SELECT key FROM jobs
             WHERE audio_complete = 1 AND metadata_complete = 1 AND completed_at <= ?1",
        )?;
        let keys = query
            .query_map([cutoff], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        ensure!(
            keys.iter().all(|key| hex_digest(key, 64)),
            "キューの録音識別子が不正です。"
        );
        Ok(keys)
    }

    /// Remove expired managed spool copies while keeping their completed jobs.
    pub fn prune_expired_spool(&self, cutoff: i64) -> Result<usize> {
        let spool = self.root.join("spool");
        ensure!(
            fs::symlink_metadata(&spool)?.file_type().is_dir(),
            "キューのローカル保存先が通常のディレクトリではありません。"
        );
        let mut removed = 0;
        for key in self.expired(cutoff)? {
            let path = spool.join(key);
            match fs::symlink_metadata(&path) {
                Ok(metadata) => {
                    ensure!(
                        metadata.file_type().is_file(),
                        "キューのローカルコピーに通常ファイル以外の項目があります。"
                    );
                    fs::remove_file(&path)?;
                    removed += 1;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        #[cfg(unix)]
        if removed != 0 {
            File::open(spool)?.sync_all()?;
        }
        Ok(removed)
    }

    pub(crate) fn completed_recording(
        &self,
        key: &str,
    ) -> Result<Option<(Recording, Reservation)>> {
        let row: Option<(String, Option<String>)> = self
            .db
            .query_row(
                "SELECT recording, plan FROM jobs
             WHERE key = ?1 AND audio_complete = 1 AND metadata_complete = 1",
                [key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((recording, plan)) = row else {
            return Ok(None);
        };
        let recording: Recording = serde_json::from_str(&recording)?;
        recording.validate()?;
        ensure!(
            recording.identity() == key,
            "キューの録音識別子が一致しません。"
        );
        let plan = plan.context("完了した録音の Drive ID が見つかりません。")?;
        Ok(Some((recording, serde_json::from_str(&plan)?)))
    }

    /// Latch an authorized device deletion attempt before a command can be sent.
    ///
    /// The attempt remains recorded even if the device's acknowledgement is
    /// lost. A subsequent sync must not automatically repeat the command.
    pub fn reserve_device_deletion(&mut self, key: &str) -> Result<bool> {
        ensure!(hex_digest(key, 64), "キューの録音識別子が不正です。");
        let inserted = self.db.execute(
            "INSERT OR IGNORE INTO device_deletion_attempts (key, started_at)
             SELECT key, unixepoch('now') FROM jobs
             WHERE key = ?1 AND audio_complete = 1 AND metadata_complete = 1 AND plan IS NOT NULL",
            [key],
        )?;
        Ok(inserted == 1)
    }

    pub(crate) fn has_device_deletion_attempt(&self, key: &str) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM device_deletion_attempts WHERE key = ?1)",
            [key],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn jobs(&self) -> Result<Vec<Job>> {
        let mut query = self.db.prepare(
            "SELECT key, recording, plan,
                    audio_session, audio_complete, audio_retry_at, audio_attempts,
                    metadata_session, metadata_complete, metadata_retry_at, metadata_attempts
             FROM jobs
             WHERE audio_complete = 0 OR metadata_complete = 0
             ORDER BY rowid",
        )?;
        let mut rows = query.query([])?;
        let mut jobs = Vec::new();
        while let Some(row) = rows.next()? {
            let recording: String = row.get(1)?;
            let plan: Option<String> = row.get(2)?;
            jobs.push(Job {
                key: row.get(0)?,
                recording: serde_json::from_str(&recording)?,
                plan: plan.as_deref().map(serde_json::from_str).transpose()?,
                audio: Progress::read(row, 3)?,
                metadata: Progress::read(row, 7)?,
            });
        }
        Ok(jobs)
    }

    pub(crate) fn blob(&self, key: &str) -> PathBuf {
        self.root.join("spool").join(key)
    }

    pub(crate) fn set_plan(&mut self, key: &str, plan: &Reservation) -> Result<()> {
        let encoded = serde_json::to_string(plan)?;
        self.db.execute(
            "UPDATE jobs SET plan = ?2 WHERE key = ?1 AND plan IS NULL",
            params![key, encoded],
        )?;
        let stored: String =
            self.db
                .query_row("SELECT plan FROM jobs WHERE key = ?1", [key], |row| {
                    row.get(0)
                })?;
        ensure!(
            encoded == stored,
            "the reserved Drive IDs of an existing job cannot change"
        );
        Ok(())
    }

    pub(crate) fn set_session(
        &mut self,
        key: &str,
        part: Part,
        session: Option<&str>,
    ) -> Result<()> {
        let stage = stage_column(part);
        self.db.execute(
            &format!(
                "UPDATE jobs SET {stage}_session = ?2 WHERE key = ?1 AND {stage}_complete = 0"
            ),
            params![key, session],
        )?;
        Ok(())
    }

    pub(crate) fn mark_done(&mut self, key: &str, part: Part) -> Result<()> {
        let stage = stage_column(part);
        let other = match part {
            Part::Audio => "metadata",
            Part::Metadata => "audio",
        };
        self.db.execute(
            &format!(
                "UPDATE jobs
                 SET {stage}_complete = 1, {stage}_session = NULL, {stage}_retry_at = 0,
                     completed_at = CASE WHEN {other}_complete = 1
                         THEN coalesce(completed_at, unixepoch('now'))
                         ELSE completed_at END
                 WHERE key = ?1"
            ),
            [key],
        )?;
        Ok(())
    }

    pub(crate) fn mark_retry(&mut self, key: &str, part: Part, retry_at: i64) -> Result<()> {
        let stage = stage_column(part);
        self.db.execute(
            &format!(
                "UPDATE jobs
                 SET {stage}_retry_at = ?2, {stage}_attempts = min({stage}_attempts + 1, 4294967295)
                 WHERE key = ?1 AND {stage}_complete = 0"
            ),
            params![key, retry_at],
        )?;
        Ok(())
    }

    /// Retries of one resumable session must use identical JSON bytes.
    pub(crate) fn sidecar_payload(&mut self, key: &str, proposed: &[u8]) -> Result<Vec<u8>> {
        self.db.execute(
            "UPDATE jobs SET sidecar_payload = ?2 WHERE key = ?1 AND sidecar_payload IS NULL",
            params![key, proposed],
        )?;
        Ok(self.db.query_row(
            "SELECT sidecar_payload FROM jobs WHERE key = ?1",
            [key],
            |row| row.get(0),
        )?)
    }
}

impl Progress {
    fn read(row: &rusqlite::Row<'_>, offset: usize) -> rusqlite::Result<Self> {
        Ok(Self {
            session: row.get(offset)?,
            complete: row.get(offset + 1)?,
            retry_at: row.get(offset + 2)?,
            attempts: row.get(offset + 3)?,
        })
    }
}

fn stage_column(part: Part) -> &'static str {
    match part {
        Part::Audio => "audio",
        Part::Metadata => "metadata",
    }
}

fn create_private_directory(path: &Path) -> Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(path)
        .context("could not create the queue directory")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            fs::metadata(path)?.permissions().mode() & 0o022 == 0,
            "the queue directory must not be writable by other users"
        );
    }
    Ok(())
}

fn open_private_file(path: &Path) -> Result<File> {
    if let Some(file) = existing_file(path)? {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            ensure!(
                file.metadata()?.permissions().mode() & 0o077 == 0,
                "queue state files must only be accessible by their owner"
            );
        }
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok(options.open(path)?)
}

fn existing_file(path: &Path) -> Result<Option<File>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(
                metadata.file_type().is_file(),
                "queue state contains a non-regular file"
            );
            Ok(Some(File::open(path)?))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn verify_copy(mut input: impl Read, mut output: impl Write, recording: &Recording) -> Result<()> {
    let mut size = 0;
    let mut sha256 = Sha256::new();
    let mut md5 = Md5::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        size += count as u64;
        ensure!(
            size <= recording.size_bytes,
            "local audio is larger than its recorded size"
        );
        let bytes = &buffer[..count];
        output.write_all(bytes)?;
        sha256.update(bytes);
        md5.update(bytes);
    }
    ensure!(
        size == recording.size_bytes
            && format!("{:x}", sha256.finalize()) == recording.sha256
            && format!("{:x}", md5.finalize()) == recording.md5,
        "local audio does not match its recorded size and hashes"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recording(bytes: &[u8]) -> Recording {
        Recording {
            original_name: "2026Dec08-093000-Rec01.hda".into(),
            size_bytes: bytes.len() as u64,
            sha256: format!("{:x}", Sha256::digest(bytes)),
            md5: format!("{:x}", Md5::digest(bytes)),
            codec: None,
            channels: None,
            duration_seconds: None,
            synced_by: "test".into(),
        }
    }

    fn plan() -> Reservation {
        Reservation {
            primary_id: "audio-id".into(),
            sidecar_id: Some("metadata-id".into()),
            parent_id: Some("folder-id".into()),
        }
    }

    #[test]
    fn either_stage_can_finish_first_and_the_other_can_resume_after_restart() -> Result<()> {
        for successful in [Part::Audio, Part::Metadata] {
            let temporary = tempfile::tempdir()?;
            let root = temporary.path().join("queue");
            let source = temporary.path().join("original.hda");
            let bytes = b"recording bytes";
            fs::write(&source, bytes)?;
            let recording = recording(bytes);
            let waiting = match successful {
                Part::Audio => Part::Metadata,
                Part::Metadata => Part::Audio,
            };

            let key = {
                let mut queue = Queue::open(&root)?;
                queue.bind("first-account", "project")?;
                let key = queue.enqueue(&recording, &source)?;
                queue.set_plan(&key, &plan())?;
                queue.set_session(&key, successful, Some("finished-session"))?;
                queue.set_session(&key, waiting, Some("resume-session"))?;
                queue.mark_done(&key, successful)?;
                queue.mark_retry(&key, waiting, 1234)?;
                assert_eq!(
                    queue.sidecar_payload(&key, b"original-json")?,
                    b"original-json"
                );
                assert_eq!(queue.enqueue(&recording, &source)?, key);
                key
            };

            fs::write(&source, b"changed source")?;
            let mut queue = Queue::open(&root)?;
            queue.bind("first-account", "project")?;
            let mut job = queue.jobs()?;
            assert_eq!(job.len(), 1);
            let job = job.pop().unwrap();
            assert_eq!(job.key, key);
            assert_eq!(job.recording.original_name, recording.original_name);
            assert_eq!(job.plan.unwrap().primary_id, "audio-id");
            let (done, pending) = match successful {
                Part::Audio => (job.audio, job.metadata),
                Part::Metadata => (job.metadata, job.audio),
            };
            assert!(done.complete);
            assert!(done.session.is_none());
            assert!(!pending.complete);
            assert_eq!(pending.session.as_deref(), Some("resume-session"));
            assert_eq!(pending.attempts, 1);
            assert_eq!(pending.retry_at, 1234);
            assert_eq!(queue.sidecar_payload(&key, b"new-json")?, b"original-json");
            assert_eq!(fs::read(queue.blob(&key))?, bytes);

            queue.mark_done(&key, waiting)?;
            assert!(queue.jobs()?.is_empty());
        }
        Ok(())
    }

    #[test]
    fn binding_reservation_and_spooled_data_are_not_replaced() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().join("queue");
        let source = temporary.path().join("original.hda");
        fs::write(&source, b"good data")?;
        let mut queue = Queue::open(&root)?;
        assert!(Queue::open(&root).is_err());
        queue.bind("account", "coordinator")?;
        assert!(queue.bind("account", "other-coordinator").is_err());
        assert!(queue.bind("other-account", "coordinator").is_err());

        let recording = recording(b"good data");
        let key = queue.enqueue(&recording, &source)?;
        queue.set_plan(&key, &plan())?;
        queue.set_plan(&key, &plan())?;
        let conflicting = Reservation {
            primary_id: "different-id".into(),
            ..plan()
        };
        assert!(queue.set_plan(&key, &conflicting).is_err());
        assert_eq!(
            queue.jobs()?[0].plan.as_ref().unwrap().primary_id,
            "audio-id"
        );
        assert_eq!(fs::read(&source)?, b"good data");
        assert_eq!(fs::read(queue.blob(&key))?, b"good data");
        Ok(())
    }

    #[test]
    fn an_invalid_recording_is_not_written_to_the_spool_or_queue() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().join("queue");
        let source = temporary.path().join("original.hda");
        fs::write(&source, b"bad-data")?;
        let recording = recording(b"gooddata");
        let mut queue = Queue::open(&root)?;
        assert!(queue.enqueue(&recording, &source).is_err());
        assert!(!queue.blob(&recording.identity()).exists());
        assert!(queue.jobs()?.is_empty());
        assert_eq!(fs::read(&source)?, b"bad-data");
        Ok(())
    }

    #[test]
    fn retention_preserves_pending_jobs_and_completed_identity_after_pruning() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().join("queue");
        let source = temporary.path().join("original.hda");
        let mut queue = Queue::open(&root)?;
        let complete = recording(b"complete");
        fs::write(&source, b"complete")?;
        let key = queue.enqueue(&complete, &source)?;
        queue.mark_done(&key, Part::Audio)?;
        assert!(!queue.completed(&key)?);
        assert!(queue.expired(i64::MAX)?.is_empty());
        queue.mark_done(&key, Part::Metadata)?;
        assert!(queue.completed(&key)?);
        queue
            .db
            .execute("UPDATE jobs SET completed_at = 1234 WHERE key = ?1", [&key])?;
        queue.mark_done(&key, Part::Metadata)?;
        assert!(queue.expired(1233)?.is_empty());
        assert_eq!(queue.expired(1234)?, HashSet::from([key.clone()]));

        fs::write(&source, b"pending")?;
        let pending = queue.enqueue(&recording(b"pending"), &source)?;
        queue.mark_done(&pending, Part::Metadata)?;
        let pruned = queue.prune_expired_spool(1234)?;
        assert_eq!(pruned, 1);
        assert_eq!(queue.prune_expired_spool(1234)?, 0);
        assert_eq!(fs::read(&source)?, b"pending");
        assert_eq!(fs::read(queue.blob(&pending))?, b"pending");
        assert!(!queue.blob(&key).exists());
        drop(queue);

        let mut reopened = Queue::open(&root)?;
        assert_eq!(reopened.enqueue(&complete, &source)?, key);
        assert!(!reopened.blob(&key).exists());
        assert!(reopened.completed(&key)?);
        Ok(())
    }

    #[test]
    fn previous_schema_starts_retention_at_the_migration_date() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().join("queue");
        let source = temporary.path().join("original.hda");
        fs::write(&source, b"complete")?;
        let mut queue = Queue::open(&root)?;
        let key = queue.enqueue(&recording(b"complete"), &source)?;
        queue.mark_done(&key, Part::Metadata)?;
        queue.mark_done(&key, Part::Audio)?;
        queue
            .db
            .execute_batch("ALTER TABLE jobs DROP COLUMN completed_at;")?;
        let earliest = queue
            .db
            .query_row("SELECT unixepoch('now')", [], |row| row.get::<_, i64>(0))?;
        drop(queue);

        let reopened = Queue::open(&root)?;
        assert!(reopened.expired(earliest - 1)?.is_empty());
        assert_eq!(reopened.expired(i64::MAX)?, HashSet::from([key.clone()]));
        assert!(reopened.blob(&key).exists());
        Ok(())
    }

    #[test]
    fn deletion_attempt_is_never_issued_twice_even_after_reopen() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().join("queue");
        let source = temporary.path().join("original.hda");
        fs::write(&source, b"test")?;
        let mut queue = Queue::open(&root)?;
        let key = queue.enqueue(&recording(b"test"), &source)?;
        assert!(!queue.reserve_device_deletion(&key)?);
        queue.set_plan(&key, &plan())?;
        queue.mark_done(&key, Part::Audio)?;
        assert!(!queue.reserve_device_deletion(&key)?);
        queue.mark_done(&key, Part::Metadata)?;
        assert!(queue.reserve_device_deletion(&key)?);
        assert!(!queue.reserve_device_deletion(&key)?);
        drop(queue);
        let mut reopened = Queue::open(&root)?;
        assert!(reopened.has_device_deletion_attempt(&key)?);
        assert!(!reopened.reserve_device_deletion(&key)?);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn pruning_rejects_a_spool_symlink() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().join("queue");
        let source = temporary.path().join("original.hda");
        fs::write(&source, b"test")?;
        let mut queue = Queue::open(&root)?;
        let key = queue.enqueue(&recording(b"test"), &source)?;
        queue.mark_done(&key, Part::Audio)?;
        queue.mark_done(&key, Part::Metadata)?;
        let external = temporary.path().join("external");
        fs::rename(root.join("spool"), &external)?;
        std::os::unix::fs::symlink(&external, root.join("spool"))?;
        assert!(queue.prune_expired_spool(i64::MAX).is_err());
        assert_eq!(fs::read(external.join(&key))?, b"test");
        Ok(())
    }
}
