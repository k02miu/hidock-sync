use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::Context;
use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use md5::Md5;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::{net::TcpListener, sync::Barrier, task::JoinHandle, time::timeout};

use crate::{
    model::{Part, Reservation, Sidecar, FOLDER_MIME},
    Coordinator, DriveClient, Engine, Layout, Queue, Recording, Result,
};

const COORDINATOR_TOKEN: &str = "test-coordinator-token-at-least-32-bytes";
const TEST_NAME: &str = "2026Dec08-093000-Rec01.hda";
const DRIVE_CHUNK: usize = 1024 * 1024;

#[tokio::test]
async fn deletion_proof_requires_fresh_complete_drive_audio_and_semantic_sidecar() -> Result<()> {
    let server = Server::start(None, false).await?;
    let engine = server.engine()?;
    let temporary = tempfile::tempdir()?;
    let path = temporary.path().join("sample.hda");
    let bytes = b"verified device audio";
    fs::write(&path, bytes)?;
    let record = recording(bytes, "test");
    let mut queue = Queue::open(&temporary.path().join("queue"))?;
    let key = queue.enqueue(&record, &path)?;
    let keys = HashSet::from([key.clone()]);
    assert!(engine
        .verified_deletions(&mut queue, &keys)
        .await?
        .is_empty());
    assert_eq!(engine.drain(&mut queue, false).await?.pending, 0);

    let proofs = engine.verified_deletions(&mut queue, &keys).await?;
    assert_eq!(proofs.len(), 1);
    assert_eq!(proofs[0].key, key);
    assert_eq!(proofs[0].md5, record.md5);
    assert_eq!(proofs[0].sha256, record.sha256);
    let (_, plan) = queue.completed_recording(&key)?.unwrap();
    let sidecar_id = plan.sidecar_id.unwrap();
    let starts = server.state.store.lock().unwrap().starts.len();

    // Change a byte without changing the size or any private metadata.
    {
        let mut store = server.state.store.lock().unwrap();
        let audio = store.files.get_mut(&plan.primary_id).unwrap();
        audio.body.as_mut().unwrap()[0] ^= 1;
    }
    assert!(engine.verified_deletions(&mut queue, &keys).await.is_err());
    {
        let mut store = server.state.store.lock().unwrap();
        let audio = store.files.get_mut(&plan.primary_id).unwrap();
        audio.body.as_mut().unwrap()[0] ^= 1;
    }

    // The byte checksums are valid for the new JSON. Its contents must still
    // reference the same reserved audio.
    {
        let mut store = server.state.store.lock().unwrap();
        let file = store.files.get_mut(&sidecar_id).unwrap();
        let mut wrong: serde_json::Value = serde_json::from_slice(file.body.as_ref().unwrap())?;
        wrong["drive_file_id"] = json!("wrong-audio-id");
        file.body = Some(serde_json::to_vec(&wrong)?);
    }
    assert!(engine.verified_deletions(&mut queue, &keys).await.is_err());
    {
        let mut store = server.state.store.lock().unwrap();
        store.files.remove(&sidecar_id);
    }
    assert!(engine.verified_deletions(&mut queue, &keys).await.is_err());
    assert!(queue.reserve_device_deletion(&key)?);
    assert!(engine
        .verified_deletions(&mut queue, &keys)
        .await?
        .is_empty());
    assert_eq!(server.state.store.lock().unwrap().starts.len(), starts);
    Ok(())
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Specification {
    id: String,
    name: String,
    mime_type: String,
    parents: Vec<String>,
    app_properties: BTreeMap<String, String>,
}

impl Specification {
    fn part(&self) -> Part {
        match self.app_properties.get("hidock_part").map(String::as_str) {
            Some("audio") => Part::Audio,
            Some("metadata") => Part::Metadata,
            _ => panic!("upload without a known part"),
        }
    }
}

struct StoredFile {
    spec: Specification,
    body: Option<Vec<u8>>,
}

struct Session {
    spec: Specification,
    expected: usize,
    body: Vec<u8>,
}

struct Interruption {
    part: Part,
    offset: usize,
    accepted: usize,
}

#[derive(Default)]
struct Store {
    next_id: usize,
    reservations: HashMap<String, Reservation>,
    files: HashMap<String, StoredFile>,
    sessions: HashMap<String, Session>,
    interruption: Option<Interruption>,
    starts: Vec<(Part, String)>,
    probes: Vec<(Part, usize)>,
    expired_probes: usize,
    chunks: Vec<(Part, usize)>,
    conflicts: Vec<Part>,
    recording_reservation_conflicts: usize,
}

struct Server {
    origin: String,
    state: Arc<FakeDrive>,
    task: JoinHandle<()>,
}

struct FakeDrive {
    origin: String,
    store: Mutex<Store>,
    concurrent_recording_reservations: Option<Barrier>,
    concurrent_final_chunks: Option<Barrier>,
}

impl Server {
    async fn start(interruption: Option<Interruption>, concurrent: bool) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .context("could not bind fake Drive HTTP to loopback")?;
        let origin = format!("http://{}/", listener.local_addr()?);
        let state = Arc::new(FakeDrive {
            origin: origin.clone(),
            store: Mutex::new(Store {
                interruption,
                ..Store::default()
            }),
            concurrent_recording_reservations: concurrent.then(|| Barrier::new(2)),
            concurrent_final_chunks: concurrent.then(|| Barrier::new(2)),
        });
        let app = Router::new()
            .route("/drive/v3/about", get(about))
            .route("/drive/v3/files/generateIds", get(generate_ids))
            .route("/drive/v3/files/{id}", get(get_file))
            .route("/drive/v3/files", post(create_folder))
            .route("/upload/drive/v3/files", post(start_upload).put(upload))
            .route("/v1/allocations/{key}", get(get_reservation).put(reserve))
            .with_state(state.clone());

        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Ok(Self {
            origin,
            state,
            task,
        })
    }

    fn engine(&self) -> Result<Engine> {
        Ok(Engine::new(
            DriveClient::mock(&self.origin)?,
            Coordinator::new(&self.origin, COORDINATOR_TOKEN)?,
            Layout::new("HiDock P1", "YYYY/YYYY-MM-DD")?,
        ))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn about() -> Json<serde_json::Value> {
    Json(json!({ "user": { "permissionId": "test-drive-account" } }))
}

#[derive(Deserialize)]
struct GenerateIds {
    count: usize,
}

async fn generate_ids(
    State(state): State<Arc<FakeDrive>>,
    Query(query): Query<GenerateIds>,
) -> Json<serde_json::Value> {
    let mut store = state.store.lock().unwrap();
    let mut ids = Vec::new();
    for _ in 0..query.count {
        store.next_id += 1;
        ids.push(format!("file-{}", store.next_id));
    }
    Json(json!({ "ids": ids }))
}

async fn get_reservation(State(state): State<Arc<FakeDrive>>, Path(key): Path<String>) -> Response {
    let store = state.store.lock().unwrap();
    match store.reservations.get(&key) {
        Some(plan) => Json(plan).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn reserve(
    State(state): State<Arc<FakeDrive>>,
    Path(key): Path<String>,
    Json(candidate): Json<Reservation>,
) -> Response {
    let is_recording = candidate.sidecar_id.is_some();
    if let Some(barrier) = state
        .concurrent_recording_reservations
        .as_ref()
        .filter(|_| is_recording)
    {
        barrier.wait().await;
    }
    let mut store = state.store.lock().unwrap();
    let chosen = store
        .reservations
        .entry(key)
        .or_insert_with(|| candidate.clone())
        .clone();
    if is_recording && chosen != candidate {
        store.recording_reservation_conflicts += 1;
    }
    Json(chosen).into_response()
}

#[derive(Deserialize)]
struct GetFile {
    alt: Option<String>,
}

async fn get_file(
    State(state): State<Arc<FakeDrive>>,
    Path(id): Path<String>,
    Query(query): Query<GetFile>,
) -> Response {
    let store = state.store.lock().unwrap();
    let Some(file) = store.files.get(&id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if query.alt.as_deref() == Some("media") {
        return file.body.clone().unwrap().into_response();
    }
    let parents = file
        .spec
        .parents
        .iter()
        .map(|parent| {
            if parent == "root" {
                "drive-root-id"
            } else {
                parent.as_str()
            }
        })
        .collect::<Vec<_>>();
    Json(json!({
        "id": file.spec.id,
        "name": file.spec.name,
        "mimeType": file.spec.mime_type,
        "parents": parents,
        "trashed": false,
        "appProperties": file.spec.app_properties,
        "size": file.body.as_ref().map(|bytes| bytes.len().to_string()),
        "md5Checksum": file.body.as_ref().map(|bytes| format!("{:x}", Md5::digest(bytes))),
        "sha256Checksum": file.body.as_ref().map(|bytes| format!("{:x}", Sha256::digest(bytes))),
    }))
    .into_response()
}

async fn create_folder(
    State(state): State<Arc<FakeDrive>>,
    Json(spec): Json<Specification>,
) -> StatusCode {
    assert_eq!(spec.mime_type, FOLDER_MIME);
    let mut store = state.store.lock().unwrap();
    if store.files.contains_key(&spec.id) {
        return StatusCode::CONFLICT;
    }
    store
        .files
        .insert(spec.id.clone(), StoredFile { spec, body: None });
    StatusCode::OK
}

async fn start_upload(
    State(state): State<Arc<FakeDrive>>,
    headers: HeaderMap,
    Json(spec): Json<Specification>,
) -> Response {
    let expected = headers["x-upload-content-length"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(
        headers["x-upload-content-type"].to_str().unwrap(),
        spec.mime_type
    );
    let mut store = state.store.lock().unwrap();
    if store.files.contains_key(&spec.id) {
        store.conflicts.push(spec.part());
        return StatusCode::CONFLICT.into_response();
    }

    store.starts.push((spec.part(), spec.id.clone()));
    store.next_id += 1;
    let upload_id = format!("upload-{}", store.next_id);
    store.sessions.insert(
        upload_id.clone(),
        Session {
            spec,
            expected,
            body: Vec::new(),
        },
    );
    let location = format!(
        "{}upload/drive/v3/files?upload_id={upload_id}",
        state.origin
    );
    (StatusCode::OK, [(header::LOCATION, location)]).into_response()
}

#[derive(Deserialize)]
struct SessionQuery {
    upload_id: String,
}

async fn upload(
    State(state): State<Arc<FakeDrive>>,
    Query(query): Query<SessionQuery>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let range = headers[header::CONTENT_RANGE]
        .to_str()
        .unwrap()
        .strip_prefix("bytes ")
        .unwrap();
    let (range, total) = range.split_once('/').unwrap();
    let total: usize = total.parse().unwrap();
    if range == "*" {
        let mut store = state.store.lock().unwrap();
        let Some(session) = store.sessions.get(&query.upload_id) else {
            store.expired_probes += 1;
            return StatusCode::NOT_FOUND.into_response();
        };
        assert!(bytes.is_empty());
        assert_eq!(session.expected, total);
        let received = session.body.len();
        let part = session.spec.part();
        store.probes.push((part, received));
        return remaining(received);
    }

    let (offset, last) = range.split_once('-').unwrap();
    let offset: usize = offset.parse().unwrap();
    let last: usize = last.parse().unwrap();
    assert_eq!(last + 1, offset + bytes.len());
    assert!(last < total);
    if let Some(barrier) = state
        .concurrent_final_chunks
        .as_ref()
        .filter(|_| last + 1 == total)
    {
        barrier.wait().await;
    }

    let mut store = state.store.lock().unwrap();
    let Some(session) = store.sessions.get(&query.upload_id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    assert_eq!(session.body.len(), offset);
    assert_eq!(session.expected, total);
    let part = session.spec.part();
    let id = session.spec.id.clone();
    store.chunks.push((part, offset));
    if store.files.contains_key(&id) {
        store.conflicts.push(part);
        return StatusCode::CONFLICT.into_response();
    }

    let interruption = store
        .interruption
        .take_if(|interruption| interruption.part == part && interruption.offset == offset);
    let session = store.sessions.get_mut(&query.upload_id).unwrap();
    let accepted = interruption
        .as_ref()
        .map_or(bytes.len(), |interruption| interruption.accepted);
    session.body.extend_from_slice(&bytes[..accepted]);
    let received = session.body.len();
    if received == total {
        let Session { spec, body, .. } = store.sessions.remove(&query.upload_id).unwrap();
        store.files.insert(
            id,
            StoredFile {
                spec,
                body: Some(body),
            },
        );
    }
    if interruption.is_some() {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::RETRY_AFTER, "120")],
        )
            .into_response()
    } else if received == total {
        StatusCode::CREATED.into_response()
    } else {
        remaining(received)
    }
}

fn remaining(received: usize) -> Response {
    if received == 0 {
        return StatusCode::PERMANENT_REDIRECT.into_response();
    }
    let received_range = format!("bytes=0-{}", received - 1);
    (
        StatusCode::PERMANENT_REDIRECT,
        [(header::RANGE, received_range)],
    )
        .into_response()
}

fn recording(bytes: &[u8], synced_by: &str) -> Recording {
    Recording {
        original_name: TEST_NAME.into(),
        size_bytes: bytes.len() as u64,
        sha256: format!("{:x}", Sha256::digest(bytes)),
        md5: format!("{:x}", Md5::digest(bytes)),
        codec: Some("opus".into()),
        channels: Some(1),
        duration_seconds: Some(2.5),
        synced_by: synced_by.into(),
    }
}

fn assert_recording_pair(store: &Store, bytes: &[u8], expected: &Recording) -> Sidecar {
    assert_eq!(store.files.len(), 5);
    let mut folders = store.files.values().filter(|file| file.body.is_none());
    let root = folders.find(|file| file.spec.name == "HiDock P1").unwrap();
    assert_eq!(root.spec.parents, ["root"]);
    let year = store
        .files
        .values()
        .find(|file| file.spec.name == "2026")
        .unwrap();
    assert_eq!(year.spec.parents, [root.spec.id.as_str()]);
    let day = store
        .files
        .values()
        .find(|file| file.spec.name == "2026-12-08")
        .unwrap();
    assert_eq!(day.spec.parents, [year.spec.id.as_str()]);

    let audio = store
        .files
        .values()
        .find(|file| file.spec.name == "2026-12-08_093000_Rec_01.hda")
        .unwrap();
    let metadata = store
        .files
        .values()
        .find(|file| file.spec.name == "2026-12-08_093000_Rec_01.json")
        .unwrap();
    assert_eq!(audio.spec.parents, [day.spec.id.as_str()]);
    assert_eq!(metadata.spec.parents, [day.spec.id.as_str()]);
    assert_eq!(audio.body.as_deref(), Some(bytes));
    let sidecar: Sidecar = serde_json::from_slice(metadata.body.as_ref().unwrap()).unwrap();
    assert_eq!(sidecar.drive_file_id, audio.spec.id);
    assert_eq!(sidecar.original_name, TEST_NAME);
    assert_eq!(sidecar.sha256, expected.sha256);
    assert_eq!(sidecar.size_bytes, bytes.len() as u64);
    assert_eq!(sidecar.channels, Some(1));
    sidecar
}

#[tokio::test]
async fn two_independent_clients_submit_same_recording_and_accept_valid_winner() -> Result<()> {
    let server = Server::start(None, true).await?;
    let mac = server.engine()?;
    let android = server.engine()?;
    let temporary = tempfile::tempdir()?;
    let source = temporary.path().join("sample.hda");
    let bytes = b"sample audio bytes";
    fs::write(&source, bytes)?;

    let mut mac_queue = Queue::open(&temporary.path().join("mac"))?;
    let mut android_queue = Queue::open(&temporary.path().join("android"))?;
    let example = recording(bytes, "mac");
    mac_queue.enqueue(&example, &source)?;
    android_queue.enqueue(&recording(bytes, "android"), &source)?;

    let (mac_result, android_result) = timeout(Duration::from_secs(15), async {
        tokio::join!(
            mac.drain(&mut mac_queue, false),
            android.drain(&mut android_queue, false)
        )
    })
    .await?;
    for outcome in [mac_result?, android_result?] {
        assert_eq!(outcome.audio_completed, 1, "{outcome:?}");
        assert_eq!(outcome.metadata_completed, 1, "{outcome:?}");
        assert_eq!(outcome.pending, 0);
        assert!(outcome.issues.is_empty());
    }

    let store = server.state.store.lock().unwrap();
    assert_eq!(store.reservations.len(), 4);
    assert_eq!(store.recording_reservation_conflicts, 1);
    assert_eq!(
        store
            .starts
            .iter()
            .filter(|(part, _)| *part == Part::Audio)
            .count(),
        2
    );
    assert_eq!(
        store
            .starts
            .iter()
            .filter(|(part, _)| *part == Part::Metadata)
            .count(),
        2
    );
    assert_eq!(store.conflicts, [Part::Audio, Part::Metadata]);
    let sidecar = assert_recording_pair(&store, bytes, &example);
    assert!(matches!(sidecar.synced_by.as_str(), "mac" | "android"));
    Ok(())
}

#[tokio::test]
async fn resumes_after_only_audio_failed() -> Result<()> {
    assert_failure_recovery(Part::Audio, DRIVE_CHUNK, 19, Recovery::Resume).await
}

#[tokio::test]
async fn resumes_after_only_metadata_failed() -> Result<()> {
    assert_failure_recovery(Part::Metadata, 0, 19, Recovery::Resume).await
}

#[tokio::test]
async fn reconciles_a_commit_reported_as_a_server_error() -> Result<()> {
    assert_failure_recovery(Part::Audio, DRIVE_CHUNK, 113, Recovery::Committed).await
}

#[tokio::test]
async fn starts_a_new_session_with_the_same_id_after_expiry() -> Result<()> {
    assert_failure_recovery(Part::Metadata, 0, 19, Recovery::Expired).await
}

#[derive(Clone, Copy)]
enum Recovery {
    Resume,
    Committed,
    Expired,
}

async fn assert_failure_recovery(
    failed_part: Part,
    failure_offset: usize,
    accepted: usize,
    recovery: Recovery,
) -> Result<()> {
    let server = Server::start(
        Some(Interruption {
            part: failed_part,
            offset: failure_offset,
            accepted,
        }),
        false,
    )
    .await?;
    let temporary = tempfile::tempdir()?;
    let root = temporary.path().join("queue");
    let source = temporary.path().join("sample.hda");
    let bytes: Vec<u8> = (0..DRIVE_CHUNK + 113)
        .map(|index| (index % 113) as u8)
        .collect();
    fs::write(&source, &bytes)?;
    let recording = recording(&bytes, "mac");
    let plan;
    {
        let mut queue = Queue::open(&root)?;
        queue.enqueue(&recording, &source)?;
        let first = server.engine()?.drain(&mut queue, false).await?;
        assert_eq!(first.pending, 1, "{first:?}");
        assert_eq!(
            first.audio_completed,
            usize::from(failed_part == Part::Metadata)
        );
        assert_eq!(
            first.metadata_completed,
            usize::from(failed_part == Part::Audio)
        );
        assert_eq!(first.issues.len(), 1);
        assert_eq!(first.issues[0].stage, failed_part.name());
        assert!(first.issues[0].message.contains("503"));
        let jobs = queue.jobs()?;
        plan = jobs[0].plan.clone().unwrap();
        let (failed, successful) = match failed_part {
            Part::Audio => (&jobs[0].audio, &jobs[0].metadata),
            Part::Metadata => (&jobs[0].metadata, &jobs[0].audio),
        };
        assert!(!failed.complete && failed.session.is_some());
        assert_eq!(failed.attempts, 1);
        assert!(successful.complete && successful.session.is_none());
    }

    if matches!(recovery, Recovery::Expired) {
        let mut store = server.state.store.lock().unwrap();
        assert_eq!(store.sessions.len(), 1);
        let expired_upload_id = store.sessions.keys().next().unwrap().clone();
        let expired_session = store.sessions.remove(&expired_upload_id).unwrap();
        assert_eq!(expired_session.spec.part(), failed_part);
        assert_eq!(expired_session.body.len(), failure_offset + accepted);
    }

    let mut restarted_queue = Queue::open(&root)?;
    let engine = server.engine()?;
    let before_deadline = engine.drain(&mut restarted_queue, false).await?;
    assert_eq!(before_deadline.pending, 1);
    assert_eq!(
        before_deadline.audio_completed + before_deadline.metadata_completed,
        0
    );
    assert!(before_deadline.issues.is_empty());
    assert!(before_deadline.next_retry_at.is_some());

    let retried = engine.drain(&mut restarted_queue, true).await?;
    assert_eq!(retried.pending, 0, "{retried:?}");
    assert_eq!(
        retried.audio_completed,
        usize::from(failed_part == Part::Audio)
    );
    assert_eq!(
        retried.metadata_completed,
        usize::from(failed_part == Part::Metadata)
    );
    assert!(retried.issues.is_empty());
    assert!(restarted_queue.jobs()?.is_empty());

    let store = server.state.store.lock().unwrap();
    let sidecar_id = plan.sidecar_id.as_deref().unwrap();
    let mut expected_starts = vec![
        (Part::Audio, plan.primary_id.as_str()),
        (Part::Metadata, sidecar_id),
    ];
    match recovery {
        Recovery::Resume => {
            let resumed_offset = failure_offset + accepted;
            assert_eq!(store.probes, [(failed_part, resumed_offset)]);
            assert!(store.chunks.contains(&(failed_part, resumed_offset)));
            assert_eq!(store.expired_probes, 0);
        }
        Recovery::Committed => {
            assert!(
                store.probes.is_empty(),
                "the committed ID can be fetched directly"
            );
            assert_eq!(
                store.chunks,
                [
                    (Part::Audio, 0),
                    (Part::Audio, failure_offset),
                    (Part::Metadata, 0)
                ],
                "the committed audio must not be uploaded again"
            );
            assert_eq!(store.expired_probes, 0);
        }
        Recovery::Expired => {
            expected_starts.push((Part::Metadata, sidecar_id));
            assert_eq!(store.expired_probes, 1);
            assert!(store.probes.is_empty());
            assert_eq!(
                store
                    .chunks
                    .iter()
                    .filter_map(|(part, offset)| (*part == failed_part).then_some(*offset))
                    .collect::<Vec<_>>(),
                [0, 0],
                "the expired upload must start at offset zero"
            );
        }
    }
    assert_eq!(
        store
            .starts
            .iter()
            .map(|(part, id)| (*part, id.as_str()))
            .collect::<Vec<_>>(),
        expected_starts,
        "every upload and retry must use its original reserved ID"
    );
    let sidecar = assert_recording_pair(&store, &bytes, &recording);
    assert_eq!(sidecar.drive_file_id, plan.primary_id);
    assert!(store
        .files
        .contains_key(plan.sidecar_id.as_deref().unwrap()));
    Ok(())
}
