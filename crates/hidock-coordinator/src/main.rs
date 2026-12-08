use std::{
    env,
    fs::OpenOptions,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{bail, Context, Result};
use axum::{
    extract::{DefaultBodyLimit, Path as RoutePath, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

const HELP: &str = "HiDock Drive ID coordinator

Use one shared coordinator for both clients. Keep its database on persistent
local storage. For access from another device, put the listener behind an
HTTPS reverse proxy and configure both clients with the same HTTPS endpoint
and token.

Environment:
  HIDOCK_COORDINATOR_TOKEN   Required shared bearer token (32+ characters)
  HIDOCK_COORDINATOR_DB      SQLite file (default: ./hidock-coordinator.sqlite3)
  HIDOCK_COORDINATOR_BIND    Bind address (default: 127.0.0.1:7788)
";

#[tokio::main]
async fn main() -> Result<()> {
    match env::args_os().nth(1).as_deref() {
        Some(arg) if arg == "--help" || arg == "-h" => {
            print!("{HELP}");
            return Ok(());
        }
        Some(_) => bail!("unknown argument. Run hidock-coordinator --help"),
        None => {}
    }
    let token = env::var("HIDOCK_COORDINATOR_TOKEN")
        .context("set HIDOCK_COORDINATOR_TOKEN to the clients' shared secret")?;
    if token.len() < 32 || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
        bail!("HIDOCK_COORDINATOR_TOKEN must have at least 32 visible ASCII characters");
    }
    let auth = Sha256::digest(token.as_bytes()).into();
    drop(token);
    let database = env::var_os("HIDOCK_COORDINATOR_DB")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("hidock-coordinator.sqlite3"));
    let bind: SocketAddr = env::var("HIDOCK_COORDINATOR_BIND")
        .unwrap_or_else(|_| "127.0.0.1:7788".into())
        .parse()
        .context("invalid HIDOCK_COORDINATOR_BIND")?;

    let store = Store::open(&database)?;
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .context("cannot bind coordinator listener")?;
    eprintln!("HiDock coordinator listening on {}", listener.local_addr()?);
    axum::serve(listener, router(store, auth)).await?;
    Ok(())
}

fn router(store: Store, auth: [u8; 32]) -> Router {
    Router::new()
        .route(
            "/v1/allocations/{key}",
            get(lookup_allocation).put(reserve_allocation),
        )
        .layer(DefaultBodyLimit::max(4096))
        .layer(middleware::from_fn_with_state(auth, authenticate))
        .with_state(store)
}

async fn authenticate(State(auth): State<[u8; 32]>, request: Request, next: Next) -> Response {
    let authorized = bearer(request.headers()).is_some_and(|token| {
        let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        bool::from(auth.ct_eq(&digest))
    });
    let mut response = if authorized {
        next.run(request).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
        )
            .into_response()
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let value = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    let (scheme, token) = value.split_once(' ')?;
    scheme.eq_ignore_ascii_case("Bearer").then_some(token)
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Reservation {
    primary_id: String,
    sidecar_id: Option<String>,
    parent_id: Option<String>,
}

impl Reservation {
    fn is_valid(&self) -> bool {
        valid_id(&self.primary_id)
            && self
                .sidecar_id
                .as_deref()
                .is_none_or(|id| valid_id(id) && id != self.primary_id && self.parent_id.is_some())
            && self.parent_id.as_deref().is_none_or(|id| {
                valid_id(id) && id != self.primary_id && self.sidecar_id.as_deref() != Some(id)
            })
    }
}

fn valid_key(key: &str) -> bool {
    key.len() == 64
        && key
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 256
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

#[derive(Clone)]
struct Store(Arc<Mutex<Connection>>);

impl Store {
    fn open(path: &Path) -> Result<Self> {
        if path.as_os_str().is_empty() || path == Path::new(":memory:") {
            bail!("HIDOCK_COORDINATOR_DB must identify a persistent SQLite file");
        }
        let mut options = OpenOptions::new();
        options.append(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options
            .open(path)
            .context("cannot create coordinator database")?;
        let connection = Connection::open(path).context("cannot open coordinator database")?;
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.execute_batch(
            "PRAGMA synchronous = FULL;
             CREATE TABLE IF NOT EXISTS reservations (
                 key TEXT NOT NULL PRIMARY KEY,
                 primary_id TEXT NOT NULL,
                 sidecar_id TEXT,
                 parent_id TEXT
             );",
        )?;
        Ok(Self(Arc::new(Mutex::new(connection))))
    }

    fn lookup(&self, key: &str) -> Result<Option<Reservation>> {
        let connection = self
            .0
            .lock()
            .map_err(|_| anyhow::anyhow!("database lock poisoned"))?;
        Ok(read(&connection, key)?)
    }

    fn reserve(&self, key: &str, candidate: Reservation) -> Result<Reservation> {
        let mut connection = self
            .0
            .lock()
            .map_err(|_| anyhow::anyhow!("database lock poisoned"))?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "INSERT INTO reservations (key, primary_id, sidecar_id, parent_id)
             VALUES (?1, ?2, ?3, ?4) ON CONFLICT(key) DO NOTHING",
            params![
                key,
                candidate.primary_id,
                candidate.sidecar_id,
                candidate.parent_id
            ],
        )?;
        let winner = read(&transaction, key)?.context("reservation missing after insert")?;
        transaction.commit()?;
        Ok(winner)
    }
}

fn read(connection: &Connection, key: &str) -> rusqlite::Result<Option<Reservation>> {
    connection
        .query_row(
            "SELECT primary_id, sidecar_id, parent_id FROM reservations WHERE key = ?1",
            [key],
            |row| {
                Ok(Reservation {
                    primary_id: row.get(0)?,
                    sidecar_id: row.get(1)?,
                    parent_id: row.get(2)?,
                })
            },
        )
        .optional()
}

async fn lookup_allocation(
    State(store): State<Store>,
    RoutePath(key): RoutePath<String>,
) -> Result<Json<Reservation>, StatusCode> {
    if !valid_key(&key) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let result = run_database(move || store.lookup(&key)).await?;
    result.map(Json).ok_or(StatusCode::NOT_FOUND)
}

async fn reserve_allocation(
    State(store): State<Store>,
    RoutePath(key): RoutePath<String>,
    Json(candidate): Json<Reservation>,
) -> Result<Json<Reservation>, StatusCode> {
    if !valid_key(&key) || !candidate.is_valid() {
        return Err(StatusCode::BAD_REQUEST);
    }
    run_database(move || store.reserve(&key, candidate))
        .await
        .map(Json)
}

async fn run_database<T: Send + 'static>(
    task: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T, StatusCode> {
    let result = tokio::task::spawn_blocking(task)
        .await
        .map_err(anyhow::Error::from)
        .and_then(std::convert::identity);
    result.map_err(|error| {
        eprintln!("Coordinator database request failed: {error:#}");
        StatusCode::SERVICE_UNAVAILABLE
    })
}

#[cfg(test)]
mod tests;
