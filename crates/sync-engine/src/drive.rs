use std::{
    collections::BTreeMap,
    net::IpAddr,
    time::{Duration, Instant},
};

use anyhow::{anyhow, ensure, Context};
use reqwest::{
    header::{CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, LOCATION, RANGE, RETRY_AFTER},
    Client, RequestBuilder, Response, StatusCode, Url,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::{model::Reservation, Result};

const DRIVE_BASE: &str = "https://www.googleapis.com/";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const FILE_FIELDS: &str =
    "id,name,mimeType,parents,trashed,size,md5Checksum,sha256Checksum,appProperties";
const METADATA_LIMIT: usize = 64 * 1024;

pub enum DriveAuth {
    AccessToken(String),
    RefreshToken {
        client_id: String,
        client_secret: Option<String>,
        refresh_token: String,
    },
}

pub struct DriveClient {
    http: Client,
    base: Url,
    auth: DriveAuth,
    cached_token: Mutex<Option<CachedToken>>,
    request_gate: Option<Box<dyn Fn() -> bool + Send + Sync>>,
}

struct CachedToken {
    value: String,
    valid_until: Instant,
}

#[derive(Debug, thiserror::Error)]
#[error("{operation} に失敗しました (HTTP {status})")]
pub(crate) struct HttpFailure {
    operation: &'static str,
    status: StatusCode,
    pub retry_after: Option<u64>,
}

impl HttpFailure {
    pub(crate) fn restart_session(&self) -> bool {
        self.status.is_client_error()
            && !matches!(
                self.status,
                StatusCode::UNAUTHORIZED | StatusCode::TOO_MANY_REQUESTS
            )
    }
}

fn http_error(operation: &'static str, response: &Response) -> anyhow::Error {
    HttpFailure {
        operation,
        status: response.status(),
        retry_after: response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse().ok()),
    }
    .into()
}

fn transport_error(error: reqwest::Error) -> anyhow::Error {
    error.without_url().into()
}

fn client() -> Result<Client> {
    Ok(Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(60))
        .build()?)
}

async fn json<T: DeserializeOwned>(operation: &'static str, response: Response) -> Result<T> {
    if !response.status().is_success() {
        return Err(http_error(operation, &response));
    }
    response.json().await.map_err(transport_error)
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DriveFile {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    #[serde(default)]
    pub parents: Vec<String>,
    #[serde(default)]
    pub trashed: bool,
    pub size: Option<String>,
    pub md5_checksum: Option<String>,
    pub sha256_checksum: Option<String>,
    #[serde(default)]
    pub app_properties: BTreeMap<String, String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NewFile<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub mime_type: &'a str,
    pub parents: [&'a str; 1],
    pub app_properties: BTreeMap<String, String>,
}

pub(crate) enum UploadStep {
    Complete,
    Continue(u64),
    Expired,
    Conflict,
}

pub(crate) enum Start {
    Session(String),
    Conflict,
}

impl DriveClient {
    pub fn new(auth: DriveAuth) -> Result<Self> {
        Self::with_base(auth, Url::parse(DRIVE_BASE)?)
    }

    fn with_base(auth: DriveAuth, base: Url) -> Result<Self> {
        match &auth {
            DriveAuth::AccessToken(token) => ensure!(
                !token.trim().is_empty(),
                "Drive のアクセストークンが空です。"
            ),
            DriveAuth::RefreshToken {
                client_id,
                refresh_token,
                ..
            } => {
                ensure!(
                    !client_id.trim().is_empty() && !refresh_token.trim().is_empty(),
                    "Drive の OAuth 設定が不完全です。"
                );
            }
        }
        Ok(Self {
            http: client()?,
            base,
            auth,
            cached_token: Mutex::new(None),
            request_gate: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn mock(base: &str) -> Result<Self> {
        Self::with_base(
            DriveAuth::AccessToken("test-access-token".into()),
            Url::parse(base)?,
        )
    }

    /// Stop starting network requests while the host's network policy blocks uploads.
    pub fn with_request_gate(mut self, gate: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.request_gate = Some(Box::new(gate));
        self
    }

    fn require_network(&self) -> Result<()> {
        ensure!(
            self.request_gate.as_ref().is_none_or(|allowed| allowed()),
            "アップロードが許可されるネットワークを待っています。"
        );
        Ok(())
    }

    async fn access_token(&self, rejected: Option<&str>) -> Result<String> {
        let (client_id, client_secret, refresh_token) = match &self.auth {
            DriveAuth::AccessToken(token) => return Ok(token.clone()),
            DriveAuth::RefreshToken {
                client_id,
                client_secret,
                refresh_token,
            } => (client_id, client_secret, refresh_token),
        };
        let mut cache = self.cached_token.lock().await;
        if let Some(cached) = cache.as_ref() {
            if cached.valid_until > Instant::now() && rejected != Some(cached.value.as_str()) {
                return Ok(cached.value.clone());
            }
        }

        let mut form = vec![
            ("client_id", client_id.as_str()),
            ("refresh_token", refresh_token.as_str()),
            ("grant_type", "refresh_token"),
        ];
        if let Some(secret) = client_secret {
            form.push(("client_secret", secret));
        }
        self.require_network()?;
        let response = self
            .http
            .post(TOKEN_URL)
            .form(&form)
            .send()
            .await
            .map_err(transport_error)?;
        #[derive(Deserialize)]
        struct Token {
            access_token: String,
            expires_in: u64,
        }
        let token: Token = json("Google OAuth トークン更新", response).await?;
        ensure!(
            !token.access_token.is_empty(),
            "Google OAuth の応答にアクセストークンがありません。"
        );
        *cache = Some(CachedToken {
            value: token.access_token.clone(),
            valid_until: Instant::now()
                + Duration::from_secs(token.expires_in.clamp(1, 24 * 3600).saturating_sub(60)),
        });
        Ok(token.access_token)
    }

    async fn send(&self, build: impl Fn() -> RequestBuilder) -> Result<Response> {
        self.require_network()?;
        let token = self.access_token(None).await?;
        self.require_network()?;
        let response = build()
            .bearer_auth(&token)
            .send()
            .await
            .map_err(transport_error)?;
        if response.status() != StatusCode::UNAUTHORIZED
            || !matches!(self.auth, DriveAuth::RefreshToken { .. })
        {
            return Ok(response);
        }
        self.require_network()?;
        let renewed = self.access_token(Some(&token)).await?;
        self.require_network()?;
        build()
            .bearer_auth(renewed)
            .send()
            .await
            .map_err(transport_error)
    }

    pub(crate) async fn account(&self) -> Result<String> {
        #[derive(Deserialize)]
        struct About {
            user: User,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct User {
            permission_id: String,
        }
        let url = self.base.join("drive/v3/about")?;
        let data: About = json(
            "Drive アカウントの確認",
            self.send(|| {
                self.http
                    .get(url.clone())
                    .query(&[("fields", "user(permissionId)")])
            })
            .await?,
        )
        .await?;
        ensure!(
            !data.user.permission_id.is_empty(),
            "Drive アカウントの識別子がありません。"
        );
        Ok(data.user.permission_id)
    }

    pub(crate) async fn generate_ids(&self, count: usize) -> Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Ids {
            ids: Vec<String>,
        }
        let url = self.base.join("drive/v3/files/generateIds")?;
        let count_query = count.to_string();
        let data: Ids = json(
            "Drive ID の事前生成",
            self.send(|| {
                self.http.get(url.clone()).query(&[
                    ("count", count_query.as_str()),
                    ("space", "drive"),
                    ("type", "files"),
                ])
            })
            .await?,
        )
        .await?;
        ensure!(
            data.ids.len() == count && data.ids.iter().all(|id| valid_drive_id(id)),
            "事前生成 ID の応答が不正です。"
        );
        Ok(data.ids)
    }

    pub(crate) async fn file(&self, id: &str) -> Result<Option<DriveFile>> {
        let url = self.file_url(id)?;
        let response = self
            .send(|| self.http.get(url.clone()).query(&[("fields", FILE_FIELDS)]))
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok(Some(json("Drive ファイル情報の確認", response).await?))
    }

    pub(crate) async fn metadata_body(&self, id: &str) -> Result<Vec<u8>> {
        let url = self.file_url(id)?;
        let mut response = self
            .send(|| self.http.get(url.clone()).query(&[("alt", "media")]))
            .await?;
        if !response.status().is_success() {
            return Err(http_error("Drive メタデータ JSON の検証", &response));
        }
        let mut content = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
            ensure!(
                chunk.len() <= METADATA_LIMIT - content.len(),
                "Drive 上のメタデータ JSON が大きすぎます。"
            );
            content.extend_from_slice(&chunk);
        }
        Ok(content)
    }

    fn file_url(&self, id: &str) -> Result<Url> {
        ensure!(valid_drive_id(id), "Drive ファイル ID が不正です。");
        Ok(self.base.join(&format!("drive/v3/files/{id}"))?)
    }

    /// A false result denotes a concurrent create using this same reserved ID.
    pub(crate) async fn create_folder(&self, metadata: &NewFile<'_>) -> Result<bool> {
        let url = self.base.join("drive/v3/files")?;
        let response = self
            .send(|| self.http.post(url.clone()).json(metadata))
            .await?;
        match response.status() {
            StatusCode::CONFLICT => Ok(false),
            status if status.is_success() => Ok(true),
            _ => Err(http_error("Drive フォルダ作成", &response)),
        }
    }

    pub(crate) async fn start(&self, metadata: &NewFile<'_>, length: u64) -> Result<Start> {
        let url = self.base.join("upload/drive/v3/files")?;
        let response = self
            .send(|| {
                self.http
                    .post(url.clone())
                    .query(&[("uploadType", "resumable"), ("fields", FILE_FIELDS)])
                    .header("X-Upload-Content-Type", metadata.mime_type)
                    .header("X-Upload-Content-Length", length.to_string())
                    .json(metadata)
            })
            .await?;
        if response.status() == StatusCode::CONFLICT {
            return Ok(Start::Conflict);
        }
        if !response.status().is_success() {
            return Err(http_error("Drive resumable upload の開始", &response));
        }
        let location = response
            .headers()
            .get(LOCATION)
            .and_then(|value| value.to_str().ok())
            .context("Drive が再開 URL を返しませんでした。")?;
        let session = self.session_url(location)?;
        Ok(Start::Session(session.to_string()))
    }

    pub(crate) async fn probe(&self, location: &str, length: u64) -> Result<UploadStep> {
        let url = self.session_url(location)?;
        let response = self
            .send(|| {
                self.http
                    .put(url.clone())
                    .header(CONTENT_LENGTH, "0")
                    .header(CONTENT_RANGE, format!("bytes */{length}"))
            })
            .await?;
        upload_step(response, length)
    }

    pub(crate) async fn chunk(
        &self,
        location: &str,
        offset: u64,
        length: u64,
        mime_type: &str,
        bytes: Vec<u8>,
    ) -> Result<UploadStep> {
        let url = self.session_url(location)?;
        let end = offset + bytes.len() as u64 - 1;
        let bytes = bytes::Bytes::from(bytes);
        let response = self
            .send(|| {
                self.http
                    .put(url.clone())
                    .header(CONTENT_TYPE, mime_type)
                    .header(CONTENT_RANGE, format!("bytes {offset}-{end}/{length}"))
                    .body(bytes.clone())
            })
            .await?;
        upload_step(response, length)
    }

    fn session_url(&self, location: &str) -> Result<Url> {
        let url = Url::parse(location).map_err(|_| anyhow!("Drive の再開 URL が不正です。"))?;
        ensure!(
            url.origin() == self.base.origin()
                && url.path() == "/upload/drive/v3/files"
                && url.username().is_empty()
                && url.password().is_none()
                && url.fragment().is_none(),
            "Drive 以外への再開 URL を拒否しました。"
        );
        Ok(url)
    }
}

fn upload_step(response: Response, length: u64) -> Result<UploadStep> {
    match response.status() {
        StatusCode::OK | StatusCode::CREATED => Ok(UploadStep::Complete),
        StatusCode::PERMANENT_REDIRECT => {
            let Some(range) = response.headers().get(RANGE) else {
                return Ok(UploadStep::Continue(0));
            };
            let last = range
                .to_str()
                .ok()
                .and_then(|range| range.strip_prefix("bytes=0-"))
                .and_then(|end| end.parse::<u64>().ok())
                .context("Drive の再開 Range が不正です。")?;
            ensure!(
                last < length - 1,
                "Drive の未完了 Range が送信サイズを超えています。"
            );
            Ok(UploadStep::Continue(last + 1))
        }
        StatusCode::NOT_FOUND | StatusCode::GONE => Ok(UploadStep::Expired),
        StatusCode::CONFLICT => Ok(UploadStep::Conflict),
        _ => Err(http_error("Drive チャンク送信", &response)),
    }
}

pub struct Coordinator {
    http: Client,
    base: Url,
    token: String,
}

impl Coordinator {
    pub fn new(base: &str, token: &str) -> Result<Self> {
        let mut url =
            Url::parse(base).map_err(|_| anyhow!("共有 ID サーバーの URL が不正です。"))?;
        let is_loopback = url.host_str().is_some_and(|host| {
            host.trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
        });
        ensure!(
            (url.scheme() == "https" || url.scheme() == "http" && is_loopback)
                && url.host_str().is_some()
                && url.username().is_empty() && url.password().is_none()
                && url.path() == "/" && url.query().is_none() && url.fragment().is_none(),
            "共有 ID サーバーには HTTPS オリジンまたはローカルのループバック URL を指定してください。"
        );
        ensure!(
            token.len() >= 32,
            "共有 ID サーバーのトークンには32バイト以上を指定してください。"
        );
        url.set_path("/");
        Ok(Self {
            http: client()?,
            base: url,
            token: token.into(),
        })
    }

    pub(crate) fn identity(&self) -> &str {
        self.base.as_str()
    }

    pub(crate) async fn get(&self, key: &str) -> Result<Option<Reservation>> {
        let url = self.base.join(&format!("v1/allocations/{key}"))?;
        let response = self
            .http
            .get(url)
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(transport_error)?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok(Some(json("共有 Drive ID の取得", response).await?))
    }

    pub(crate) async fn reserve(&self, key: &str, candidate: &Reservation) -> Result<Reservation> {
        let url = self.base.join(&format!("v1/allocations/{key}"))?;
        let response = self
            .http
            .put(url)
            .bearer_auth(&self.token)
            .json(candidate)
            .send()
            .await
            .map_err(transport_error)?;
        json("共有 Drive ID の予約", response).await
    }
}

pub(crate) fn valid_drive_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 200
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}
