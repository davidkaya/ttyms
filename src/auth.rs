use anyhow::{Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use rand::RngExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, Zeroizing};

use crate::config::Config;

const KEYRING_SERVICE: &str = "ttyms-teams-client";
const KEYRING_USER: &str = "default";
const SCOPES: &str = "User.Read User.ReadBasic.All Chat.ReadWrite ChatMessage.Read ChatMessage.Send Presence.Read Presence.ReadWrite Team.ReadBasic.All Channel.ReadBasic.All ChannelMessage.Read.All ChannelMessage.Send Files.ReadWrite offline_access";

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct DeviceCodeResponse {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub interval: u64,
    pub message: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct TokenResponse {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_in: u64,
    pub token_type: String,
    #[serde(default)]
    pub obtained_at: u64,
}

impl Drop for TokenResponse {
    fn drop(&mut self) {
        self.access_token.zeroize();
        if let Some(ref mut rt) = self.refresh_token {
            rt.zeroize();
        }
    }
}

impl TokenResponse {
    pub fn is_expired(&self) -> bool {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        now >= self.obtained_at + self.expires_in.saturating_sub(60)
    }

    pub fn with_timestamp(mut self) -> Self {
        self.obtained_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        self
    }
}

#[derive(Debug, Deserialize)]
struct TokenError {
    error: String,
    error_description: Option<String>,
}

fn keyring_entry(name: &str) -> keyring::Result<keyring::Entry> {
    keyring::Entry::new(KEYRING_SERVICE, name)
}

fn token_file_path() -> Result<std::path::PathBuf> {
    Ok(crate::config::config_dir()?.join(".tokens"))
}

fn token_artifact_paths() -> Result<Vec<std::path::PathBuf>> {
    let canonical = token_file_path()?;
    let parent = canonical
        .parent()
        .context("Token file has no parent directory")?
        .to_path_buf();
    let mut paths = vec![canonical];
    for entry in std::fs::read_dir(parent)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(".tokens.") && name.ends_with(".tmp") {
            paths.push(entry.path());
        }
    }
    Ok(paths)
}

fn remove_plaintext_token_artifacts() -> Result<usize> {
    let mut removed = 0;
    let mut failures = Vec::new();
    for path in token_artifact_paths()? {
        match std::fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => failures.push(format!("{}: {e}", path.display())),
        }
    }
    if failures.is_empty() {
        Ok(removed)
    } else {
        anyhow::bail!("Failed to remove token artifact(s): {}", failures.join("; "))
    }
}

fn store_token(token: &TokenResponse, config: &Config) -> Result<()> {
    // Try keyring with split entries (each under Windows 2560 char limit).
    if store_token_keyring(token) {
        remove_plaintext_token_artifacts().context(
            "Token was stored in the OS credential manager, but stale plaintext token files could not be removed",
        )?;
        return Ok(());
    }

    if !config.allow_plaintext_token_fallback {
        eprintln!(
            "⚠ OS credential store unavailable — token will remain in memory only. \
             Set allow_plaintext_token_fallback = true to opt in to plaintext persistence."
        );
        return Ok(());
    }

    let path = token_file_path()?;
    eprintln!(
        "⚠ OS credential store unavailable — tokens are being stored as plaintext in {}",
        path.display()
    );
    store_token_file(token)
}

fn store_token_keyring(token: &TokenResponse) -> bool {
    let (Ok(at_entry), Ok(rt_entry), Ok(meta_entry)) = (
        keyring_entry("at"),
        keyring_entry("rt"),
        keyring_entry("meta"),
    ) else {
        return false;
    };

    // Invalidate the completion marker before changing either secret. Even if the process
    // terminates mid-write, the loader cannot accept mixed generations without this marker.
    match meta_entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => {}
        Err(_) => return false,
    }

    let rollback = || {
        let _ = at_entry.delete_credential();
        let _ = rt_entry.delete_credential();
    };

    if at_entry.set_password(&token.access_token).is_err()
        || rt_entry
            .set_password(token.refresh_token.as_deref().unwrap_or(""))
            .is_err()
    {
        rollback();
        return false;
    }

    // Write the versioned completion marker last. The loader rejects partial or legacy state.
    let meta = format!("v1,{},{}", token.expires_in, token.obtained_at);
    if meta_entry.set_password(&meta).is_err() {
        rollback();
        return false;
    }
    true
}

fn store_token_file(token: &TokenResponse) -> Result<()> {
    let path = token_file_path()?;
    store_token_file_at(&path, token)
}

fn store_token_file_at(path: &std::path::Path, token: &TokenResponse) -> Result<()> {
    use std::io::Write;

    let json = Zeroizing::new(serde_json::to_string(token)?);
    let parent = path
        .parent()
        .context("Token file has no parent directory")?;
    let temp_path = parent.join(format!(".tokens.{}.tmp", uuid::Uuid::new_v4()));

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }

    let result = (|| -> Result<()> {
        let mut file = options.open(&temp_path)?;
        file.write_all(json.as_bytes())?;
        file.sync_all()?;
        drop(file);

        #[cfg(windows)]
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }

        std::fs::rename(&temp_path, path)?;
        Ok(())
    })();

    if result.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    result
}

fn load_cached_token(config: &Config) -> Result<Option<TokenResponse>> {
    // Try keyring first (split entries), silently fall through on any error.
    if let Some(token) = load_token_keyring() {
        return Ok(Some(token));
    }
    if config.allow_plaintext_token_fallback {
    load_token_file()
    } else {
        Ok(None)
    }
}

fn load_token_keyring() -> Option<TokenResponse> {
    let at_entry = keyring_entry("at").ok()?;
    let rt_entry = keyring_entry("rt").ok()?;
    let meta_entry = keyring_entry("meta").ok()?;
    let access_token = at_entry.get_password().ok().filter(|s| !s.is_empty())?;
    let refresh_token = rt_entry.get_password().ok().filter(|s| !s.is_empty());
    let meta = meta_entry.get_password().ok()?;
    let mut parts = meta.split(',');
    if parts.next() != Some("v1") {
        return None;
    }
    let expires_in = parts.next()?.parse().ok()?;
    let obtained_at = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }

    Some(TokenResponse {
        access_token,
        refresh_token,
        expires_in,
        token_type: "Bearer".to_string(),
        obtained_at,
    })
}

fn load_token_file() -> Result<Option<TokenResponse>> {
    let path = token_file_path()?;
    load_token_file_at(&path)
}

fn load_token_file_at(path: &std::path::Path) -> Result<Option<TokenResponse>> {
    use std::io::Read;

    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }

    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    anyhow::ensure!(file.metadata()?.is_file(), "Token path is not a regular file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }

    let mut json = Zeroizing::new(String::new());
    file.read_to_string(&mut json)?;
    match serde_json::from_str(&json) {
        Ok(token) => Ok(Some(token)),
        Err(_) => Ok(None),
    }
}

#[derive(Debug, Default)]
pub struct LogoutReport {
    pub keyring_entries_removed: usize,
    pub plaintext_file_removed: bool,
}

impl LogoutReport {
    pub fn removed_anything(&self) -> bool {
        self.keyring_entries_removed > 0 || self.plaintext_file_removed
    }
}

pub fn clear_stored_tokens_report() -> Result<LogoutReport> {
    let mut report = LogoutReport::default();
    let mut failures = Vec::new();

    for key in ["at", "rt", "meta", KEYRING_USER] {
        match keyring_entry(key) {
            Ok(entry) => match entry.delete_credential() {
                Ok(()) => report.keyring_entries_removed += 1,
                Err(keyring::Error::NoEntry) => {}
                Err(e) => failures.push(format!("keyring entry {key:?}: {e}")),
            },
            Err(e) => failures.push(format!("keyring entry {key:?}: {e}")),
        }
    }

    match remove_plaintext_token_artifacts() {
        Ok(removed) => report.plaintext_file_removed = removed > 0,
        Err(e) => failures.push(format!("plaintext token files: {e}")),
    }

    if !failures.is_empty() {
        anyhow::bail!(
            "Local logout incomplete after removing {} credential item(s): {}",
            report.keyring_entries_removed + usize::from(report.plaintext_file_removed),
            failures.join("; ")
        );
    }

    Ok(report)
}

pub async fn get_valid_token(
    client: &reqwest::Client,
    config: &Config,
) -> Result<Option<TokenResponse>> {
    if let Some(token) = load_cached_token(config)? {
        if !token.is_expired() {
            return Ok(Some(token));
        }
        if let Some(ref refresh_tok) = token.refresh_token {
            match refresh_access_token(client, config, refresh_tok).await {
                Ok(new_token) => return Ok(Some(new_token)),
                Err(_) => return Ok(None),
            }
        }
    }
    Ok(None)
}

pub async fn request_device_code(
    client: &reqwest::Client,
    config: &Config,
) -> Result<DeviceCodeResponse> {
    let url = format!(
        "https://login.microsoftonline.com/{}/oauth2/v2.0/devicecode",
        config.tenant_id
    );
    client
        .post(&url)
        .form(&[("client_id", config.client_id.as_str()), ("scope", SCOPES)])
        .send()
        .await?
        .json::<DeviceCodeResponse>()
        .await
        .context("Failed to initiate device code flow")
}

pub async fn poll_for_token(
    client: &reqwest::Client,
    config: &Config,
    device_code: &str,
    interval: u64,
) -> Result<TokenResponse> {
    let url = format!(
        "https://login.microsoftonline.com/{}/oauth2/v2.0/token",
        config.tenant_id
    );

    loop {
        tokio::time::sleep(std::time::Duration::from_secs(interval)).await;

        let resp = client
            .post(&url)
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("client_id", config.client_id.as_str()),
                ("device_code", device_code),
            ])
            .send()
            .await?;

        let status = resp.status();
        let mut body = resp.text().await?;

        if status.is_success() {
            let result = serde_json::from_str::<TokenResponse>(&body);
            body.zeroize();
            let token = result
                .context("Failed to parse token response")?
                .with_timestamp();
            store_token(&token, config)?;
            return Ok(token);
        }

        if let Ok(error) = serde_json::from_str::<TokenError>(&body) {
            body.zeroize();
            match error.error.as_str() {
                "authorization_pending" => continue,
                "slow_down" => {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    continue;
                }
                "expired_token" => {
                    anyhow::bail!("Device code expired. Please restart and try again.")
                }
                _ => anyhow::bail!(
                    "Authentication error: {} - {}",
                    error.error,
                    error.error_description.unwrap_or_default()
                ),
            }
        }

        body.zeroize();
        anyhow::bail!("Unexpected response during authentication");
    }
}

async fn refresh_access_token(
    client: &reqwest::Client,
    config: &Config,
    refresh_tok: &str,
) -> Result<TokenResponse> {
    let url = format!(
        "https://login.microsoftonline.com/{}/oauth2/v2.0/token",
        config.tenant_id
    );

    let resp = client
        .post(&url)
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", config.client_id.as_str()),
            ("refresh_token", refresh_tok),
            ("scope", SCOPES),
        ])
        .send()
        .await?;

    let mut body = resp.text().await?;
    let result = serde_json::from_str::<TokenResponse>(&body);
    body.zeroize();
    let token = result.context("Failed to refresh token")?.with_timestamp();
    store_token(&token, config)?;
    Ok(token)
}

// ---- PKCE Browser Auth Flow ----
// More compatible with Conditional Access policies than device code flow.

pub async fn authenticate_browser(
    client: &reqwest::Client,
    config: &Config,
) -> Result<TokenResponse> {
    let code_verifier = generate_code_verifier();
    let code_challenge = compute_code_challenge(&code_verifier);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .context("Failed to start local authentication server")?;
    let port = listener.local_addr()?.port();
    let redirect_uri = format!("http://localhost:{}", port);

    let auth_url = format!(
        "https://login.microsoftonline.com/{}/oauth2/v2.0/authorize?\
         client_id={}&response_type=code&redirect_uri={}&scope={}&\
         code_challenge={}&code_challenge_method=S256&prompt=select_account",
        config.tenant_id,
        percent_encode(&config.client_id),
        percent_encode(&redirect_uri),
        percent_encode(SCOPES),
        &code_challenge,
    );

    if open::that(&auth_url).is_err() {
        println!("  Open this URL in your browser:\n  {}", auth_url);
    }

    let code = capture_auth_code(listener).await?;
    exchange_code_for_token(client, config, &code, &code_verifier, &redirect_uri).await
}

pub fn generate_code_verifier() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn compute_code_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

pub fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{:02X}", byte)),
        }
    }
    out
}

async fn capture_auth_code(listener: tokio::net::TcpListener) -> Result<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (mut stream, _) =
        tokio::time::timeout(std::time::Duration::from_secs(300), listener.accept())
    .await
    .context("Authentication timed out after 5 minutes")??;

    let mut buf = vec![0u8; 8192];
    let n = stream.read(&mut buf).await?;
    let request = String::from_utf8_lossy(&buf[..n]);

    let code = parse_auth_callback(&request)?;

    let html = "<html><body style='font-family:system-ui;text-align:center;padding:60px'>\
        <h2 style='color:#0078d4'>Authentication Successful</h2>\
        <p style='color:#666'>You can close this window and return to the terminal.</p>\
        </body></html>";
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{}",
        html.len(),
        html
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.shutdown().await;

    Ok(code)
}

pub fn parse_auth_callback(request: &str) -> Result<String> {
    let path = request
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("");

    let query = path.split('?').nth(1).unwrap_or("");
    let mut code = None;
    let mut error = None;
    let mut error_desc = None;

    for param in query.split('&') {
        let mut kv = param.splitn(2, '=');
        match kv.next() {
            Some("code") => code = kv.next().map(simple_url_decode),
            Some("error") => error = kv.next().map(simple_url_decode),
            Some("error_description") => error_desc = kv.next().map(simple_url_decode),
            _ => {}
        }
    }

    if let Some(code) = code {
        return Ok(code);
    }

    let err = error.unwrap_or_else(|| "unknown".to_string());
    let desc = error_desc.unwrap_or_default();
    anyhow::bail!("Authentication denied: {} - {}", err, desc)
}

pub fn simple_url_decode(input: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '%' => {
                let hex: String = chars.by_ref().take(2).collect();
                if let Ok(byte) = u8::from_str_radix(&hex, 16) {
                    result.push(byte as char);
                }
            }
            '+' => result.push(' '),
            _ => result.push(ch),
        }
    }
    result
}

async fn exchange_code_for_token(
    client: &reqwest::Client,
    config: &Config,
    code: &str,
    code_verifier: &str,
    redirect_uri: &str,
) -> Result<TokenResponse> {
    let url = format!(
        "https://login.microsoftonline.com/{}/oauth2/v2.0/token",
        config.tenant_id
    );

    let resp = client
        .post(&url)
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", config.client_id.as_str()),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("code_verifier", code_verifier),
            ("scope", SCOPES),
        ])
        .send()
        .await?;

    let status = resp.status();
    let mut body = resp.text().await?;

    if !status.is_success() {
        let err_msg = body.clone();
        body.zeroize();
        anyhow::bail!("Token exchange failed ({}): {}", status, err_msg);
    }

    let result = serde_json::from_str::<TokenResponse>(&body);
    body.zeroize();
    let token = result
        .context("Failed to parse token response")?
        .with_timestamp();
    store_token(&token, config)?;
    Ok(token)
}

#[cfg(all(test, unix))]
mod storage_tests {
    use super::{load_token_file_at, store_token_file_at, TokenResponse};
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn test_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ttyms-auth-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).expect("test directory should be created");
        dir
    }

    fn token() -> TokenResponse {
        TokenResponse {
            access_token: "access-secret".to_string(),
            refresh_token: Some("refresh-secret".to_string()),
            expires_in: 3600,
            token_type: "Bearer".to_string(),
            obtained_at: 123,
        }
    }

    #[test]
    fn fallback_file_is_created_privately_and_round_trips() {
        let dir = test_dir();
        let path = dir.join(".tokens");
        store_token_file_at(&path, &token()).expect("token should be stored");

        let mode = std::fs::metadata(&path)
            .expect("token metadata should be readable")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let loaded = load_token_file_at(&path)
            .expect("token should load")
            .expect("token should exist");
        assert_eq!(loaded.access_token, "access-secret");
        assert_eq!(loaded.refresh_token.as_deref(), Some("refresh-secret"));

        std::fs::remove_dir_all(dir).expect("test directory should be removed");
    }

    #[test]
    fn fallback_storage_replaces_symlink_without_touching_target() {
        let dir = test_dir();
        let victim = dir.join("victim");
        let path = dir.join(".tokens");
        std::fs::write(&victim, "do not change").expect("victim should be created");
        symlink(&victim, &path).expect("symlink should be created");

        store_token_file_at(&path, &token()).expect("token should replace the symlink");
        assert_eq!(
            std::fs::read_to_string(&victim).expect("victim should remain readable"),
            "do not change"
        );
        assert!(!std::fs::symlink_metadata(&path)
            .expect("token path should exist")
            .file_type()
            .is_symlink());

        std::fs::remove_dir_all(dir).expect("test directory should be removed");
    }

    #[test]
    fn fallback_loader_rejects_symlinks() {
        let dir = test_dir();
        let victim = dir.join("victim");
        let path = dir.join(".tokens");
        std::fs::write(
            &victim,
            serde_json::to_string(&token()).expect("token should serialize"),
        )
        .expect("victim should be created");
        symlink(&victim, &path).expect("symlink should be created");

        assert!(load_token_file_at(&path).is_err());
        std::fs::remove_dir_all(dir).expect("test directory should be removed");
    }
}
