use std::{
    collections::HashSet,
    fs::File,
    io::{Cursor, Read, Seek, SeekFrom},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{bail, ensure, Context};
use md5::Md5;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::{
    drive::{valid_drive_id, DriveFile, HttpFailure, NewFile, Start, UploadStep},
    model::{
        folder_properties, is_mp3, key, recording_properties, Part, RecordingDetails, Reservation,
        Sidecar, FOLDER_MIME,
    },
    queue::{Job, Progress},
    Coordinator, DriveClient, Layout, Queue, Recording, Result,
};

const CHUNK_SIZE: u64 = 1024 * 1024;

pub struct Engine {
    drive: DriveClient,
    coordinator: Coordinator,
    layout: Layout,
}

/// A completed recording whose reserved Drive audio and JSON were rechecked.
#[derive(Debug)]
pub struct DeletionProof {
    pub key: String,
    pub original_name: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub md5: String,
}

#[derive(Debug, Default, Serialize)]
pub struct Report {
    pub audio_completed: usize,
    pub metadata_completed: usize,
    pub pending: usize,
    pub next_retry_at: Option<i64>,
    pub issues: Vec<Issue>,
}

#[derive(Debug, Serialize)]
pub struct Issue {
    pub recording_key: String,
    pub stage: &'static str,
    pub message: String,
    pub retry_at: i64,
}

impl Engine {
    pub fn new(drive: DriveClient, coordinator: Coordinator, layout: Layout) -> Self {
        Self {
            drive,
            coordinator,
            layout,
        }
    }

    /// Revalidate completed pairs before the caller considers removing P1 originals.
    /// Only known keys from the attached recorder are eligible. No uploads or
    /// ID allocations occur in this method.
    pub async fn verified_deletions(
        &self,
        queue: &mut Queue,
        keys: &HashSet<String>,
    ) -> Result<Vec<DeletionProof>> {
        let mut candidates = Vec::new();
        for key in keys {
            if queue.has_device_deletion_attempt(key)? {
                continue;
            }
            if let Some((recording, plan)) = queue.completed_recording(key)? {
                candidates.push((key, recording, plan));
            }
        }
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        let account = self.drive.account().await?;
        queue.bind(&account, self.coordinator.identity())?;

        let mut verified = Vec::with_capacity(candidates.len());
        for (key_id, recording, plan) in candidates {
            let (sidecar_id, parent) = recording_plan(&plan)?;
            ensure!(
                parent != "root",
                "共有保存先の実際のフォルダ ID がありません。"
            );
            let lookup_key = key(&["recording-plan-v1", &account, key_id]);
            ensure!(
                self.coordinator.get(&lookup_key).await?.as_ref() == Some(&plan),
                "共有サーバーの予約済み Drive ID が一致しません。"
            );
            let details = recording.details()?;
            let stem = details.stem();
            let expected_sidecar = sidecar_for(&recording, details, &plan.primary_id);
            let sidecar_name = format!("{stem}.json");
            let sidecar_spec = NewFile {
                id: sidecar_id,
                name: &sidecar_name,
                mime_type: "application/json",
                parents: [parent],
                app_properties: recording_properties(&recording, Part::Metadata),
            };
            let sidecar = self
                .drive
                .file(sidecar_id)
                .await?
                .context("Drive に対象録音のメタデータ JSON が見つかりません。")?;
            self.verify_metadata(&sidecar, &sidecar_spec, &expected_sidecar)
                .await?;

            let audio = self
                .drive
                .file(&plan.primary_id)
                .await?
                .context("Drive に対象録音の音声が見つかりません。")?;
            let audio_spec = NewFile {
                id: &plan.primary_id,
                name: &stem,
                mime_type: "application/octet-stream",
                parents: [parent],
                app_properties: recording_properties(&recording, Part::Audio),
            };
            validate_remote(&audio, &audio_spec)?;
            verify_binary(
                &audio,
                recording.size_bytes,
                &recording.md5,
                &recording.sha256,
            )?;
            verified.push(DeletionProof {
                key: key_id.clone(),
                original_name: recording.original_name,
                size_bytes: recording.size_bytes,
                sha256: recording.sha256,
                md5: recording.md5,
            });
        }
        Ok(verified)
    }

    /// Perform a pass over due stages. Forced passes ignore deadlines once; the
    /// next pass still honors the persisted schedule.
    pub async fn drain(&self, queue: &mut Queue, force: bool) -> Result<Report> {
        let jobs = queue.jobs()?;
        let mut report = Report::default();
        let now = unix_time();
        if !jobs.iter().any(|job| job_due(job, now, force)) {
            summarize(&jobs, &mut report);
            return Ok(report);
        }

        let account = match self.drive.account().await {
            Ok(account) => account,
            Err(error) => {
                for job in &jobs {
                    defer_job(queue, job, now, force, &error, "account", &mut report)?;
                }
                summarize(&queue.jobs()?, &mut report);
                return Ok(report);
            }
        };
        queue.bind(&account, self.coordinator.identity())?;

        for job in &jobs {
            if !job_due(job, now, force) {
                continue;
            }
            let plan = match &job.plan {
                Some(plan) => plan.clone(),
                None => match self.plan(&account, job).await {
                    Ok(plan) => {
                        queue.set_plan(&job.key, &plan)?;
                        plan
                    }
                    Err(error) => {
                        defer_job(queue, job, now, force, &error, "reservation", &mut report)?;
                        continue;
                    }
                },
            };

            for part in [Part::Audio, Part::Metadata] {
                let progress = job_progress(job, part);
                if !stage_due(progress, now, force) {
                    continue;
                }
                match self.sync_part(queue, job, &plan, part).await {
                    Ok(()) => {
                        queue.mark_done(&job.key, part)?;
                        match part {
                            Part::Audio => report.audio_completed += 1,
                            Part::Metadata => report.metadata_completed += 1,
                        }
                    }
                    Err(error) => retry(queue, job, part, &error, part.name(), &mut report)?,
                }
            }
        }
        summarize(&queue.jobs()?, &mut report);
        Ok(report)
    }

    async fn plan(&self, account: &str, job: &Job) -> Result<Reservation> {
        let lookup_key = key(&["recording-plan-v1", account, &job.key]);
        if let Some(existing) = self.coordinator.get(&lookup_key).await? {
            recording_plan(&existing)?;
            return Ok(existing);
        }

        let date = job.recording.details()?.recorded_at;
        let mut parent = "root".to_owned();
        for name in self.layout.folders(date) {
            parent = self.folder(account, &parent, &name).await?;
        }
        let mut ids = self.drive.generate_ids(2).await?.into_iter();
        let candidate = Reservation {
            primary_id: ids.next().context("音声の Drive ID がありません。")?,
            sidecar_id: ids.next(),
            parent_id: Some(parent),
        };
        let planned = self.coordinator.reserve(&lookup_key, &candidate).await?;
        recording_plan(&planned)?;
        Ok(planned)
    }

    async fn folder(&self, account: &str, parent: &str, name: &str) -> Result<String> {
        let lookup_key = key(&["folder-v1", account, parent, name]);
        let plan = match self.coordinator.get(&lookup_key).await? {
            Some(plan) => plan,
            None => {
                let id = self
                    .drive
                    .generate_ids(1)
                    .await?
                    .pop()
                    .context("フォルダの Drive ID がありません。")?;
                self.coordinator
                    .reserve(
                        &lookup_key,
                        &Reservation {
                            primary_id: id,
                            sidecar_id: None,
                            parent_id: Some(parent.to_owned()),
                        },
                    )
                    .await?
            }
        };
        ensure!(
            valid_drive_id(&plan.primary_id)
                && plan.primary_id != parent
                && plan.sidecar_id.is_none()
                && plan.parent_id.as_deref() == Some(parent),
            "共有フォルダの予約が不正です。"
        );
        let properties = folder_properties(&lookup_key);
        let specification = NewFile {
            id: &plan.primary_id,
            name,
            mime_type: FOLDER_MIME,
            parents: [parent],
            app_properties: properties,
        };
        let result = match self.drive.file(specification.id).await? {
            Some(file) => file,
            None => {
                self.drive.create_folder(&specification).await?;
                self.drive.file(specification.id).await?.context(
                    "作成済みの共有フォルダを読み取れません。予約を保持して再試行します。",
                )?
            }
        };
        validate_remote(&result, &specification)?;
        ensure!(
            result.name == name && result.mime_type == FOLDER_MIME,
            "Drive フォルダの名前か種類が一致しません。"
        );
        Ok(plan.primary_id)
    }

    async fn sync_part(
        &self,
        queue: &mut Queue,
        job: &Job,
        plan: &Reservation,
        part: Part,
    ) -> Result<()> {
        let (sidecar_id, parent) = recording_plan(plan)?;
        let id = match part {
            Part::Audio => &plan.primary_id,
            Part::Metadata => sidecar_id,
        };
        let details = job.recording.details()?;
        let stem = details.stem();
        let properties = recording_properties(&job.recording, part);
        let mut spec = NewFile {
            id,
            name: &stem,
            mime_type: "application/octet-stream",
            parents: [parent],
            app_properties: properties,
        };
        let existing = self.drive.file(id).await?;

        match part {
            Part::Audio => {
                let name;
                let result = if let Some(file) = existing {
                    file
                } else {
                    let path = queue.blob(&job.key);
                    let mp3 = is_mp3(&path)?;
                    name = format!("{stem}.{}", if mp3 { "mp3" } else { "hda" });
                    spec.name = &name;
                    if mp3 {
                        spec.mime_type = "audio/mpeg";
                    }
                    let file = checked_recording(&path, &job.recording)?;
                    self.upload(queue, job, part, &spec, job.recording.size_bytes, file)
                        .await?
                };
                validate_remote(&result, &spec)?;
                verify_binary(
                    &result,
                    job.recording.size_bytes,
                    &job.recording.md5,
                    &job.recording.sha256,
                )
            }
            Part::Metadata => {
                let name = format!("{stem}.json");
                spec.name = &name;
                spec.mime_type = "application/json";
                let proposed = sidecar_for(&job.recording, details, &plan.primary_id);
                let result = if let Some(file) = existing {
                    file
                } else {
                    let bytes =
                        queue.sidecar_payload(&job.key, &serde_json::to_vec_pretty(&proposed)?)?;
                    self.upload(
                        queue,
                        job,
                        part,
                        &spec,
                        bytes.len() as u64,
                        Cursor::new(bytes),
                    )
                    .await?
                };
                self.verify_metadata(&result, &spec, &proposed).await
            }
        }
    }

    async fn verify_metadata(
        &self,
        file: &DriveFile,
        spec: &NewFile<'_>,
        proposed: &Sidecar,
    ) -> Result<()> {
        validate_remote(file, spec)?;
        ensure!(
            file.mime_type == "application/json",
            "Drive メタデータの種類が一致しません。"
        );
        let bytes = self.drive.metadata_body(spec.id).await?;
        verify_binary(
            file,
            bytes.len() as u64,
            &format!("{:x}", Md5::digest(&bytes)),
            &format!("{:x}", Sha256::digest(&bytes)),
        )?;
        verify_sidecar(&serde_json::from_slice(&bytes)?, proposed)
    }

    async fn upload(
        &self,
        queue: &mut Queue,
        job: &Job,
        part: Part,
        spec: &NewFile<'_>,
        size: u64,
        mut source: impl Read + Seek,
    ) -> Result<DriveFile> {
        let resumed = if let Some(location) = &job_progress(job, part).session {
            match check_upload_response(self.drive.probe(location, size).await, queue, job, part)? {
                UploadStep::Complete | UploadStep::Conflict => {
                    return self.committed(spec.id).await
                }
                UploadStep::Continue(offset) => Some((location.clone(), offset)),
                UploadStep::Expired => {
                    queue.set_session(&job.key, part, None)?;
                    None
                }
            }
        } else {
            None
        };
        let (location, mut position) = match resumed {
            Some(state) => state,
            None => match self.drive.start(spec, size).await? {
                Start::Conflict => return self.committed(spec.id).await,
                Start::Session(location) => {
                    queue.set_session(&job.key, part, Some(&location))?;
                    (location, 0)
                }
            },
        };

        while position < size {
            source.seek(SeekFrom::Start(position))?;
            let length = CHUNK_SIZE.min(size - position);
            let mut buffer = vec![0; length as usize];
            source.read_exact(&mut buffer)?;
            let response = self
                .drive
                .chunk(&location, position, size, spec.mime_type, buffer)
                .await;
            match check_upload_response(response, queue, job, part)? {
                UploadStep::Complete | UploadStep::Conflict => {
                    return self.committed(spec.id).await
                }
                UploadStep::Continue(next) => {
                    ensure!(
                        next > position && next <= position + length,
                        "Drive の再開オフセットが進んでいないか範囲外です。"
                    );
                    position = next;
                }
                UploadStep::Expired => {
                    queue.set_session(&job.key, part, None)?;
                    bail!("Drive 再開セッションが期限切れです。同じ Drive ID で再試行します。");
                }
            }
        }
        bail!("Drive がアップロードの完了を報告しませんでした。")
    }

    async fn committed(&self, id: &str) -> Result<DriveFile> {
        self.drive
            .file(id)
            .await?
            .context("予約した Drive ID を確認できません。同じ ID で再試行します。")
    }
}

fn check_upload_response(
    response: Result<UploadStep>,
    queue: &mut Queue,
    job: &Job,
    part: Part,
) -> Result<UploadStep> {
    if let Err(error) = &response {
        if error
            .downcast_ref::<HttpFailure>()
            .is_some_and(HttpFailure::restart_session)
        {
            queue.set_session(&job.key, part, None)?;
        }
    }
    response
}

fn recording_plan(plan: &Reservation) -> Result<(&str, &str)> {
    let sidecar = plan
        .sidecar_id
        .as_deref()
        .context("共有 JSON ID がありません。")?;
    let parent = plan
        .parent_id
        .as_deref()
        .context("共有保存先フォルダがありません。")?;
    ensure!(
        valid_drive_id(&plan.primary_id)
            && valid_drive_id(sidecar)
            && valid_drive_id(parent)
            && plan.primary_id != sidecar
            && plan.primary_id != parent
            && sidecar != parent,
        "共有録音の予約が不正です。"
    );
    Ok((sidecar, parent))
}

fn validate_remote(file: &DriveFile, expected: &NewFile<'_>) -> Result<()> {
    let [parent] = expected.parents;
    ensure!(
        file.id == expected.id
            && !file.trashed
            && file.parents.len() == 1
            && (parent == "root" || file.parents[0] == parent)
            && expected
                .app_properties
                .iter()
                .all(|(key, value)| file.app_properties.get(key) == Some(value)),
        "予約した Drive ID の識別情報または保存先が一致しません。"
    );
    Ok(())
}

fn verify_binary(file: &DriveFile, size: u64, md5: &str, sha256: &str) -> Result<()> {
    ensure!(
        file.size
            .as_deref()
            .and_then(|value| value.parse::<u64>().ok())
            == Some(size)
            && file.md5_checksum.as_deref() == Some(md5)
            && file
                .sha256_checksum
                .as_deref()
                .is_none_or(|actual| actual == sha256),
        "Drive 上のサイズまたはハッシュがローカルと一致しません。"
    );
    Ok(())
}

fn verify_sidecar(received: &Sidecar, expected: &Sidecar) -> Result<()> {
    // Another client can legitimately supply its own name and audio probe data.
    ensure!(
        received.drive_file_id == expected.drive_file_id
            && received.original_name == expected.original_name
            && received.size_bytes == expected.size_bytes
            && received.recorded_at == expected.recorded_at
            && received.mode == expected.mode
            && received.sequence == expected.sequence
            && received.sha256 == expected.sha256
            && received.md5 == expected.md5
            && !received.synced_by.trim().is_empty(),
        "Drive 上のメタデータ JSON が予約済みの録音を参照していません。"
    );
    Ok(())
}

fn sidecar_for(recording: &Recording, details: RecordingDetails, drive_file_id: &str) -> Sidecar {
    Sidecar {
        original_name: recording.original_name.clone(),
        recorded_at: details.recorded_at,
        size_bytes: recording.size_bytes,
        mode: details.mode,
        sequence: details.sequence,
        codec: recording.codec.clone(),
        channels: recording.channels,
        duration_seconds: recording.duration_seconds,
        sha256: recording.sha256.clone(),
        md5: recording.md5.clone(),
        drive_file_id: drive_file_id.to_owned(),
        synced_by: recording.synced_by.clone(),
    }
}

fn checked_recording(path: &Path, recording: &Recording) -> Result<File> {
    let mut file = File::open(path).context("キューに保存した録音を開けません。")?;
    ensure!(
        file.metadata()?.len() == recording.size_bytes,
        "キューの録音サイズが変わっています。"
    );
    let mut md5 = Md5::new();
    let mut sha256 = Sha256::new();
    let mut remaining = recording.size_bytes;
    let mut buffer = vec![0; 64 * 1024];
    while remaining > 0 {
        let length = remaining.min(buffer.len() as u64) as usize;
        file.read_exact(&mut buffer[..length])?;
        md5.update(&buffer[..length]);
        sha256.update(&buffer[..length]);
        remaining -= length as u64;
    }
    ensure!(
        format!("{:x}", md5.finalize()) == recording.md5
            && format!("{:x}", sha256.finalize()) == recording.sha256
            && file.read(&mut buffer[..1])? == 0,
        "キューの録音ハッシュが変わっています。"
    );
    file.rewind()?;
    Ok(file)
}

fn unix_time() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn job_progress(job: &Job, part: Part) -> &Progress {
    match part {
        Part::Audio => &job.audio,
        Part::Metadata => &job.metadata,
    }
}

fn stage_due(progress: &Progress, now: i64, force: bool) -> bool {
    !progress.complete && (force || progress.retry_at <= now)
}

fn job_due(job: &Job, now: i64, force: bool) -> bool {
    stage_due(&job.audio, now, force) || stage_due(&job.metadata, now, force)
}

fn retry(
    queue: &mut Queue,
    job: &Job,
    part: Part,
    error: &anyhow::Error,
    stage: &'static str,
    report: &mut Report,
) -> Result<()> {
    let attempts = job_progress(job, part).attempts;
    let delay = (5u64 << attempts.min(8)).min(900);
    let retry_after = error
        .downcast_ref::<HttpFailure>()
        .and_then(|err| err.retry_after)
        .unwrap_or(0);
    let jitter = (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos()
        % 4) as u64;
    let retry_at = unix_time()
        .saturating_add(delay.max(retry_after).min(i64::MAX as u64) as i64)
        .saturating_add(jitter as i64);
    queue.mark_retry(&job.key, part, retry_at)?;
    report.issues.push(Issue {
        recording_key: job.key.clone(),
        stage,
        message: format!("{error:#}"),
        retry_at,
    });
    Ok(())
}

fn defer_job(
    queue: &mut Queue,
    job: &Job,
    now: i64,
    force: bool,
    error: &anyhow::Error,
    stage: &'static str,
    report: &mut Report,
) -> Result<()> {
    for part in [Part::Audio, Part::Metadata] {
        if stage_due(job_progress(job, part), now, force) {
            retry(queue, job, part, error, stage, report)?;
        }
    }
    Ok(())
}

fn summarize(jobs: &[Job], report: &mut Report) {
    report.pending = jobs.len();
    report.next_retry_at = jobs
        .iter()
        .flat_map(|job| [&job.audio, &job.metadata])
        .filter(|progress| !progress.complete)
        .map(|progress| progress.retry_at)
        .min();
}
