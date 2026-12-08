//! Installed-app authorization for Drive, with credentials stored in the macOS Keychain.

use std::{
    env,
    ffi::OsString,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::OnceLock,
    time::Duration,
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use reqwest::{Client, Url};
use security_framework::passwords::{
    delete_generic_password, generic_password, set_generic_password, PasswordOptions,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sync_engine::DriveAuth;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};

const SERVICE: &str = "dev.hidock.sync";
const GOOGLE_ACCOUNT: &str = "google-refresh-token";
const COORDINATOR_ACCOUNT: &str = "coordinator-token";
const ITEM_NOT_FOUND: i32 = -25300;
const DRIVE_SCOPE: &str = "https://www.googleapis.com/auth/drive.file";
const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const CALLBACK_PATH: &str = "/";
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(180);
const MAX_CONFIG: u64 = 64 * 1024;
const MAX_CALLBACK_HEADERS: usize = 8 * 1024;
static CLIENT_CONFIG_PATH: OnceLock<PathBuf> = OnceLock::new();

#[derive(Deserialize)]
struct DesktopConfig {
    installed: DesktopClient,
}

#[derive(Deserialize)]
struct DesktopClient {
    client_id: String,
    client_secret: Option<String>,
    token_uri: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct SavedAuthorization {
    client_id: String,
    client_secret: Option<String>,
    refresh_token: String,
}

#[derive(Deserialize)]
struct AuthorizedUserFile {
    #[serde(rename = "type")]
    credential_type: String,
    #[serde(flatten)]
    authorization: SavedAuthorization,
    token_uri: Option<String>,
    scopes: Vec<String>,
}

#[derive(Deserialize)]
struct TokenResponse {
    refresh_token: String,
    scope: String,
}

pub fn configure_path(path: PathBuf) {
    let _ = CLIENT_CONFIG_PATH.set(path);
}

pub fn configured() -> bool {
    if let Some(path) = configured_env("HIDOCK_GOOGLE_AUTHORIZED_USER_JSON") {
        return Path::new(&path).is_file();
    }
    desktop_client().is_ok()
}

pub async fn connect() -> Result<()> {
    let authorization = if let Some(path) = configured_env("HIDOCK_GOOGLE_AUTHORIZED_USER_JSON") {
        imported_authorization(Path::new(&path))?
    } else {
        authorize(desktop_client()?).await?
    };
    set_generic_password(
        SERVICE,
        GOOGLE_ACCOUNT,
        &serde_json::to_vec(&authorization)?,
    )
    .context("Google の認可情報を Keychain に保存できませんでした。")
}

pub fn drive_auth() -> Result<Option<DriveAuth>> {
    let Some(bytes) = read_keychain(GOOGLE_ACCOUNT)? else {
        return Ok(None);
    };
    let authorization: SavedAuthorization = serde_json::from_slice(&bytes)
        .map_err(|_| anyhow!("Keychain の Google 認可情報を読み取れませんでした。"))?;
    Ok(Some(DriveAuth::RefreshToken {
        client_id: authorization.client_id,
        client_secret: authorization.client_secret,
        refresh_token: authorization.refresh_token,
    }))
}

pub async fn disconnect() -> Result<()> {
    // Google revocation applies to the entire Cloud project, including other
    // clients. Disconnecting this Mac only removes its local Keychain entry.
    match delete_generic_password(SERVICE, GOOGLE_ACCOUNT) {
        Ok(()) => Ok(()),
        Err(error) if error.code() == ITEM_NOT_FOUND => Ok(()),
        Err(error) => Err(error).context("Keychain の Google 認可情報を削除できませんでした。"),
    }
}

pub fn coordinator_token() -> Result<Option<String>> {
    read_keychain(COORDINATOR_ACCOUNT)?
        .map(|bytes| {
            String::from_utf8(bytes)
                .map_err(|_| anyhow!("Keychain の共有 ID サーバートークンを読み取れませんでした。"))
        })
        .transpose()
}

pub fn set_coordinator_token(token: &str) -> Result<()> {
    ensure!(
        token.len() >= 32 && token.is_ascii() && token.bytes().all(|byte| byte.is_ascii_graphic()),
        "共有 ID サーバートークンは空白を含まない32文字以上の ASCII 文字列を指定してください。"
    );
    set_generic_password(SERVICE, COORDINATOR_ACCOUNT, token.as_bytes())
        .context("共有 ID サーバートークンを Keychain に保存できませんでした。")
}

fn read_keychain(account: &str) -> Result<Option<Vec<u8>>> {
    match generic_password(PasswordOptions::new_generic_password(SERVICE, account)) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.code() == ITEM_NOT_FOUND => Ok(None),
        Err(error) => Err(error).context("Keychain を読み取れませんでした。"),
    }
}

fn configured_env(key: &str) -> Option<OsString> {
    env::var_os(key).filter(|value| !value.is_empty())
}

fn desktop_client() -> Result<DesktopClient> {
    let config = if let Some(path) = configured_env("HIDOCK_GOOGLE_CLIENT_JSON") {
        let config: DesktopConfig = read_config(Path::new(&path))?;
        config.installed
    } else if let Some(client_id) = configured_env("HIDOCK_GOOGLE_CLIENT_ID") {
        DesktopClient {
            client_id: client_id
                .into_string()
                .map_err(|_| anyhow!("Google OAuth クライアント ID が不正です。"))?,
            client_secret: configured_env("HIDOCK_GOOGLE_CLIENT_SECRET")
                .map(|value| {
                    value
                        .into_string()
                        .map_err(|_| anyhow!("Google OAuth クライアントシークレットが不正です。"))
                })
                .transpose()?,
            token_uri: None,
        }
    } else {
        let path = CLIENT_CONFIG_PATH
            .get()
            .context("デスクトップ用 Google OAuth クライアントを設定してください。")?;
        let config: DesktopConfig = read_config(path)?;
        config.installed
    };
    validate_client(&config.client_id, config.token_uri.as_deref())?;
    Ok(config)
}

fn imported_authorization(path: &Path) -> Result<SavedAuthorization> {
    let imported: AuthorizedUserFile = read_config(path)?;
    ensure!(
        imported.credential_type == "authorized_user"
            && imported.scopes.len() == 1
            && imported.scopes[0] == DRIVE_SCOPE
            && !imported.authorization.refresh_token.trim().is_empty(),
        "取り込める認可情報は drive.file のみを許可した Google ユーザー認可です。"
    );
    validate_client(
        &imported.authorization.client_id,
        imported.token_uri.as_deref(),
    )?;
    Ok(imported.authorization)
}

fn validate_client(client_id: &str, token_uri: Option<&str>) -> Result<()> {
    ensure!(
        client_id.ends_with(".apps.googleusercontent.com")
            && client_id
                .bytes()
                .all(|byte| { byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.') })
            && token_uri.is_none_or(|value| value == TOKEN_URL),
        "Google のデスクトップ用 OAuth クライアントを指定してください。"
    );
    Ok(())
}

fn read_config<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let mut bytes = Vec::new();
    File::open(path)
        .context("Google OAuth の設定ファイルを開けませんでした。")?
        .take(MAX_CONFIG + 1)
        .read_to_end(&mut bytes)
        .context("Google OAuth の設定ファイルを読み取れませんでした。")?;
    ensure!(
        bytes.len() as u64 <= MAX_CONFIG,
        "Google OAuth の設定ファイルが大きすぎます。"
    );
    serde_json::from_slice(&bytes).map_err(|_| anyhow!("Google OAuth の設定 JSON が不正です。"))
}

async fn authorize(config: DesktopClient) -> Result<SavedAuthorization> {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .context("Google 認可の待ち受けを開始できませんでした。")?;
    let redirect_uri = format!("http://{}{}", listener.local_addr()?, CALLBACK_PATH);
    let state = random_verifier()?;
    let verifier = random_verifier()?;
    let challenge = pkce_challenge(&verifier);
    let mut url = Url::parse(AUTH_URL)?;
    url.query_pairs_mut().extend_pairs([
        ("client_id", config.client_id.as_str()),
        ("redirect_uri", redirect_uri.as_str()),
        ("response_type", "code"),
        ("scope", DRIVE_SCOPE),
        ("state", state.as_str()),
        ("code_challenge", challenge.as_str()),
        ("code_challenge_method", "S256"),
        ("access_type", "offline"),
        ("prompt", "consent"),
    ]);
    let browser_opened = Command::new("/usr/bin/open")
        .arg(url.as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("既定のブラウザーを開けませんでした。")?;
    ensure!(
        browser_opened.success(),
        "既定のブラウザーを開けませんでした。"
    );

    let code = timeout(CALLBACK_TIMEOUT, wait_for_code(&listener, &state))
        .await
        .context("Google の同意画面の待ち時間を超えました。もう一度接続してください。")??;
    drop(listener);

    let mut form = vec![
        ("client_id", config.client_id.as_str()),
        ("redirect_uri", redirect_uri.as_str()),
        ("code", code.as_str()),
        ("code_verifier", verifier.as_str()),
        ("grant_type", "authorization_code"),
    ];
    if let Some(secret) = config.client_secret.as_deref() {
        form.push(("client_secret", secret));
    }
    let response = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(20))
        .build()?
        .post(TOKEN_URL)
        .form(&form)
        .send()
        .await
        .map_err(|error| error.without_url())
        .context("Google と認可コードを交換できませんでした。")?;
    ensure!(
        response.status().is_success(),
        "Google が認可コードの交換を受理しませんでした (HTTP {})。",
        response.status()
    );
    let tokens: TokenResponse = response
        .json()
        .await
        .map_err(|_| anyhow!("Google の認可応答を読み取れませんでした。"))?;
    ensure!(
        tokens.scope.split_ascii_whitespace().eq([DRIVE_SCOPE])
            && !tokens.refresh_token.trim().is_empty(),
        "drive.file のリフレッシュトークンを取得できませんでした。"
    );
    Ok(SavedAuthorization {
        client_id: config.client_id,
        client_secret: config.client_secret,
        refresh_token: tokens.refresh_token,
    })
}

fn random_verifier() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|_| anyhow!("Google 認可用の乱数を取得できませんでした。"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

enum Callback {
    Code(String),
    Denied,
}

async fn wait_for_code(listener: &TcpListener, state: &str) -> Result<String> {
    loop {
        let (mut socket, _) = listener.accept().await?;
        let callback = timeout(Duration::from_secs(3), read_callback(&mut socket, state))
            .await
            .ok()
            .flatten();
        let (status, message) = match callback {
            Some(Callback::Code(_)) => (
                "200 OK",
                "Google の認可応答を受け取りました。HiDock Sync に戻ってください。",
            ),
            Some(Callback::Denied) => (
                "200 OK",
                "Google の認可は完了しませんでした。HiDock Sync に戻ってください。",
            ),
            None => ("400 Bad Request", "無効な認可応答です。"),
        };
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n{message}",
            message.len()
        );
        // Closing the browser tab does not invalidate an already verified code.
        let _ = timeout(
            Duration::from_secs(1),
            socket.write_all(response.as_bytes()),
        )
        .await;
        match callback {
            Some(Callback::Code(code)) => return Ok(code),
            Some(Callback::Denied) => bail!("Google Drive の認可が取り消されました。"),
            None => {}
        }
    }
}

async fn read_callback(socket: &mut TcpStream, state: &str) -> Option<Callback> {
    let mut bytes = Vec::new();
    while bytes.len() < MAX_CALLBACK_HEADERS {
        let mut block = [0; 512];
        let take = block.len().min(MAX_CALLBACK_HEADERS - bytes.len());
        let count = socket.read(&mut block[..take]).await.ok()?;
        if count == 0 {
            return None;
        }
        bytes.extend_from_slice(&block[..count]);
        if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
            let line_end = bytes.iter().position(|byte| *byte == b'\r')?;
            let line = std::str::from_utf8(&bytes[..line_end]).ok()?;
            return parse_callback(line, state);
        }
    }
    None
}

fn parse_callback(line: &str, expected_state: &str) -> Option<Callback> {
    let mut words = line.split_ascii_whitespace();
    if words.next()? != "GET" {
        return None;
    }
    let target = words.next()?;
    if !matches!(words.next()?, "HTTP/1.0" | "HTTP/1.1") || words.next().is_some() {
        return None;
    }
    if target.split_once('?')?.0 != CALLBACK_PATH {
        return None;
    }
    let url = Url::parse(&format!("http://127.0.0.1{target}")).ok()?;
    if url.fragment().is_some() {
        return None;
    }
    let mut state = None;
    let mut code = None;
    let mut error = None;
    for (name, value) in url.query_pairs() {
        let field = match name.as_ref() {
            "state" => &mut state,
            "code" => &mut code,
            "error" => &mut error,
            _ => continue,
        };
        if field.replace(value).is_some() {
            return None;
        }
    }
    if state.as_deref() != Some(expected_state) {
        return None;
    }
    match (code, error) {
        (Some(code), None) if !code.is_empty() => Some(Callback::Code(code.into_owned())),
        (None, Some(error)) if !error.is_empty() => Some(Callback::Denied),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_rfc_7636_challenge() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            pkce_challenge(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn explicit_import_rejects_broad_scopes_and_foreign_token_uris() -> Result<()> {
        let mut source = tempfile::NamedTempFile::new()?;
        let mut credential = serde_json::json!({
            "type": "authorized_user",
            "client_id": "test.apps.googleusercontent.com",
            "refresh_token": "test-placeholder",
            "scopes": [DRIVE_SCOPE],
        });
        serde_json::to_writer(source.as_file_mut(), &credential)?;
        assert!(imported_authorization(source.path()).is_ok());

        credential["scopes"] = serde_json::json!([DRIVE_SCOPE, "other-scope"]);
        std::fs::write(source.path(), serde_json::to_vec(&credential)?)?;
        assert!(imported_authorization(source.path()).is_err());

        credential["scopes"] = serde_json::json!([DRIVE_SCOPE]);
        credential["token_uri"] = serde_json::json!("https://example.invalid/token");
        std::fs::write(source.path(), serde_json::to_vec(&credential)?)?;
        assert!(imported_authorization(source.path()).is_err());
        Ok(())
    }

    #[test]
    fn callback_requires_expected_state_and_single_code_or_error() {
        let prefix = "GET /?";
        let expected = "random-state";
        let valid = format!("{prefix}code=x%2Fy&state={expected} HTTP/1.1");
        assert!(matches!(
            parse_callback(&valid, expected),
            Some(Callback::Code(code)) if code == "x/y"
        ));
        let denied = format!("{prefix}error=access_denied&state={expected} HTTP/1.1");
        assert!(matches!(
            parse_callback(&denied, expected),
            Some(Callback::Denied)
        ));

        for request in [
            format!("{prefix}code=ok HTTP/1.1"),
            format!("{prefix}code=ok&state=wrong HTTP/1.1"),
            format!("{prefix}code=ok&state={expected}&state={expected} HTTP/1.1"),
            format!("{prefix}code=ok&state={expected}&error=access_denied HTTP/1.1"),
            format!("GET /favicon.ico?code=ok&state={expected} HTTP/1.1"),
        ] {
            assert!(parse_callback(&request, expected).is_none());
        }
    }
}
