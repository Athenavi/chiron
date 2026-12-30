//! Startup check and streaming download/verification against GitHub Releases.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt as _;
use reqwest::redirect::Policy;
use semver::Version;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt as _;

use crate::error::UpdateError;
use crate::hash::hex_encode;
use crate::manifest::{
    AssetRef, STABLE_CHANNEL, VerifiedManifest, is_safe_asset_name, parse_canonical_version,
    verify_manifest_envelope,
};
use crate::trust::TrustAnchor;

pub const PRODUCTION_REPOSITORY: &str = "Athenavi/chiron";
pub const PRODUCTION_CHANNEL: &str = STABLE_CHANNEL;
pub const PRODUCTION_MANIFEST_URL: &str =
    "https://github.com/Athenavi/chiron/releases/latest/download/chiron-update.json";
pub const PRODUCTION_DOWNLOAD_BASE: &str = "https://github.com/Athenavi/chiron/releases/download";

const PRODUCTION_ALLOWED_HOSTS: &[&str] = &[
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];
const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
const MAX_ASSET_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(20);
const ASSET_TIMEOUT: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Clone)]
pub struct ReleaseSource {
    manifest_url: String,
    download_base: String,
    allowed_hosts: Vec<String>,
}

impl ReleaseSource {
    pub fn chiron_stable() -> Self {
        Self {
            manifest_url: PRODUCTION_MANIFEST_URL.to_owned(),
            download_base: PRODUCTION_DOWNLOAD_BASE.to_owned(),
            allowed_hosts: PRODUCTION_ALLOWED_HOSTS
                .iter()
                .map(|host| (*host).to_owned())
                .collect(),
        }
    }

    /// Test/dry-run source injection. Production callers must use
    /// [`ReleaseSource::chiron_stable`]; no environment or config file can
    /// construct this in the shipped desktop.
    #[doc(hidden)]
    pub fn for_testing(
        manifest_url: impl Into<String>,
        download_base: impl Into<String>,
        allowed_hosts: Vec<String>,
    ) -> Self {
        Self {
            manifest_url: manifest_url.into(),
            download_base: download_base.into(),
            allowed_hosts: allowed_hosts
                .into_iter()
                .map(|host| host.to_ascii_lowercase())
                .collect(),
        }
    }

    fn is_allowed_url(&self, url: &reqwest::Url) -> bool {
        let Some(host) = url.host_str() else {
            return false;
        };
        let host_lower = host.to_ascii_lowercase();
        let allowed_host = self
            .allowed_hosts
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(&host_lower));
        allowed_host
            && (url.scheme() == "https" || matches!(host_lower.as_str(), "127.0.0.1" | "localhost"))
    }

    fn asset_url(&self, tag: &str, asset_name: &str) -> Result<reqwest::Url, UpdateError> {
        validate_tag(tag)?;
        if !is_safe_asset_name(asset_name) {
            return Err(UpdateError::UnsafePath(asset_name.to_owned()));
        }
        let raw = format!(
            "{}/{}/{}",
            self.download_base.trim_end_matches('/'),
            tag,
            asset_name
        );
        reqwest::Url::parse(&raw)
            .map_err(|error| UpdateError::Http(format!("invalid asset URL: {error}")))
    }
}

fn validate_tag(tag: &str) -> Result<(), UpdateError> {
    let raw = tag
        .strip_prefix('V')
        .ok_or_else(|| UpdateError::Manifest("release tag must start with V".to_owned()))?;
    let version = parse_canonical_version(raw)?;
    if tag != format!("V{version}") {
        return Err(UpdateError::Manifest(
            "release tag is not canonical".to_owned(),
        ));
    }
    Ok(())
}

#[derive(Debug)]
pub enum CheckOutcome {
    UpToDate { current: Version, latest: Version },
    Available(Box<UpdateInfo>),
}

#[derive(Debug, Clone)]
pub struct UpdateInfo {
    pub current: Version,
    pub latest: Version,
    pub manifest: crate::manifest::Manifest,
    pub payload_sha256: String,
    pub trust_anchor_sha256: String,
}

impl UpdateInfo {
    pub fn notes(&self) -> Option<&str> {
        self.manifest.notes.as_deref()
    }
}

pub struct UpdateClient {
    source: ReleaseSource,
    trust: Vec<TrustAnchor>,
    http: reqwest::Client,
    current_version: Version,
}

impl UpdateClient {
    /// Production stable client. `current_version` must be the desktop's
    /// compile-time version; callers should not accept it from user input.
    pub fn production(current_version: &str) -> Result<Self, UpdateError> {
        Self::with_source(
            current_version,
            ReleaseSource::chiron_stable(),
            TrustAnchor::pinned_anchors()?,
        )
    }

    pub fn with_source(
        current_version: &str,
        source: ReleaseSource,
        trust: Vec<TrustAnchor>,
    ) -> Result<Self, UpdateError> {
        let current_version = parse_canonical_version(current_version)?;
        if trust.is_empty() {
            return Err(UpdateError::Trust("no trust anchors configured".to_owned()));
        }
        let allowed = Arc::new(source.allowed_hosts.clone());
        let policy = Policy::custom(move |attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.error("too many redirects");
            }
            let url = attempt.url();
            let Some(host) = url.host_str() else {
                return attempt.error("redirect without host");
            };
            let host = host.to_ascii_lowercase();
            let allowed_host = allowed.iter().any(|item| item.eq_ignore_ascii_case(&host));
            let local_http =
                url.scheme() == "http" && matches!(host.as_str(), "127.0.0.1" | "localhost");
            if (url.scheme() == "https" || local_http) && allowed_host {
                attempt.follow()
            } else {
                attempt.error("redirect target is not an allowed update host")
            }
        });
        let mut builder = reqwest::Client::builder()
            .user_agent(format!("Chiron/{current_version}"))
            .connect_timeout(Duration::from_secs(10))
            .redirect(policy);
        if source.manifest_url.starts_with("http://127.0.0.1")
            || source.manifest_url.starts_with("http://localhost")
        {
            builder = builder.no_proxy();
        }
        let http = builder
            .build()
            .map_err(|error| UpdateError::Http(error.without_url().to_string()))?;
        Ok(Self {
            source,
            trust,
            http,
            current_version,
        })
    }

    /// Fetches and verifies the stable manifest. This never downloads an
    /// update asset and never installs anything.
    pub async fn check(&self) -> Result<CheckOutcome, UpdateError> {
        let response = self
            .http
            .get(&self.source.manifest_url)
            .timeout(MANIFEST_TIMEOUT)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(http_error)?;
        let final_url = response.url().clone();
        if !self.source.is_allowed_url(&final_url) {
            return Err(UpdateError::Http(
                "manifest response came from a non-allowed host or scheme".to_owned(),
            ));
        }
        let status = response.status();
        if !status.is_success() {
            return Err(UpdateError::HttpStatus {
                status: status.as_u16(),
                url: redact_url(&final_url),
            });
        }
        if response
            .content_length()
            .is_some_and(|len| len > MAX_MANIFEST_BYTES)
        {
            return Err(UpdateError::ResponseTooLarge {
                limit: MAX_MANIFEST_BYTES,
            });
        }
        let bytes = read_limited(response, MAX_MANIFEST_BYTES as usize).await?;
        self.check_envelope(&bytes)
    }

    /// Verifies a manifest envelope with the client's compiled-in trust anchors
    /// and applies the same channel/version/updater rules as [`Self::check`].
    /// This is the offline entry point used by the update tool and tests; it
    /// never touches the network.
    pub fn check_envelope(&self, envelope_bytes: &[u8]) -> Result<CheckOutcome, UpdateError> {
        let verified = verify_manifest_envelope(envelope_bytes, &self.trust)?;
        self.check_verified(verified)
    }

    /// Applies the check rules to an already verified manifest. Callers must
    /// only pass a [`VerifiedManifest`] produced by
    /// [`verify_manifest_envelope`] or [`Self::check_envelope`].
    pub fn check_verified(&self, verified: VerifiedManifest) -> Result<CheckOutcome, UpdateError> {
        let manifest = verified.manifest;
        if manifest.channel != PRODUCTION_CHANNEL {
            return Err(UpdateError::UnsupportedChannel(manifest.channel));
        }
        let latest = manifest.version()?;
        if latest <= self.current_version {
            return Ok(CheckOutcome::UpToDate {
                current: self.current_version.clone(),
                latest,
            });
        }
        if let Some(min_updater) = manifest.min_updater_version()?
            && min_updater > self.current_version
        {
            return Err(UpdateError::UpdaterTooOld {
                required: min_updater.to_string(),
                current: self.current_version.to_string(),
            });
        }
        Ok(CheckOutcome::Available(Box::new(UpdateInfo {
            current: self.current_version.clone(),
            latest,
            manifest,
            payload_sha256: verified.payload_sha256,
            trust_anchor_sha256: verified.trust_anchor_sha256,
        })))
    }

    pub fn current_version(&self) -> &Version {
        &self.current_version
    }

    /// Downloads one declared asset, verifies its exact size and SHA-256, then
    /// atomically publishes it as `dest_dir/<asset>`. The caller must only call
    /// this after the user has confirmed the update.
    pub async fn download_asset(
        &self,
        tag: &str,
        asset: &AssetRef,
        dest_dir: &Path,
    ) -> Result<PathBuf, UpdateError> {
        crate::manifest::validate_asset(asset, "download")?;
        if asset.size > MAX_ASSET_BYTES {
            return Err(UpdateError::ResponseTooLarge {
                limit: MAX_ASSET_BYTES,
            });
        }
        let url = self.source.asset_url(tag, &asset.asset)?;
        if !self.source.is_allowed_url(&url) {
            return Err(UpdateError::Http("asset URL is not allowed".to_owned()));
        }
        tokio::fs::create_dir_all(dest_dir).await?;
        let final_path = dest_dir.join(&asset.asset);
        let part_path = dest_dir.join(format!("{}.part", asset.asset));
        let _ = tokio::fs::remove_file(&part_path).await;

        let result = async {
            let response = self
                .http
                .get(url.clone())
                .timeout(ASSET_TIMEOUT)
                .send()
                .await
                .map_err(http_error)?;
            let final_url = response.url().clone();
            if !self.source.is_allowed_url(&final_url) {
                return Err(UpdateError::Http(
                    "asset response came from a non-allowed host or scheme".to_owned(),
                ));
            }
            let status = response.status();
            if !status.is_success() {
                return Err(UpdateError::HttpStatus {
                    status: status.as_u16(),
                    url: redact_url(&final_url),
                });
            }
            let mut file = tokio::fs::File::create(&part_path).await?;
            let mut hasher = Sha256::new();
            let mut total = 0u64;
            let mut stream = response.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(http_error)?;
                total = total.saturating_add(chunk.len() as u64);
                if total > asset.size {
                    return Err(UpdateError::SizeMismatch {
                        path: final_path.clone(),
                        expected: asset.size,
                        actual: total,
                    });
                }
                hasher.update(&chunk);
                file.write_all(&chunk).await?;
            }
            file.sync_all().await?;
            drop(file);
            if total != asset.size {
                return Err(UpdateError::SizeMismatch {
                    path: final_path.clone(),
                    expected: asset.size,
                    actual: total,
                });
            }
            let actual = hex_encode(&hasher.finalize());
            if !actual.eq_ignore_ascii_case(&asset.sha256) {
                return Err(UpdateError::DigestMismatch {
                    path: final_path.clone(),
                    expected: asset.sha256.clone(),
                    actual,
                });
            }
            Ok(())
        }
        .await;

        if let Err(error) = result {
            let _ = tokio::fs::remove_file(&part_path).await;
            return Err(error);
        }
        if tokio::fs::try_exists(&final_path).await? {
            tokio::fs::remove_file(&final_path).await?;
        }
        tokio::fs::rename(&part_path, &final_path).await?;
        Ok(final_path)
    }
}

fn http_error(error: reqwest::Error) -> UpdateError {
    UpdateError::Http(error.without_url().to_string())
}

fn redact_url(url: &reqwest::Url) -> String {
    let mut clone = url.clone();
    clone.set_query(None);
    clone.set_fragment(None);
    clone.to_string()
}

async fn read_limited(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, UpdateError> {
    let mut out = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(http_error)? {
        if out.len().saturating_add(chunk.len()) > limit {
            return Err(UpdateError::ResponseTooLarge {
                limit: limit as u64,
            });
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use rsa::RsaPrivateKey;
    use rsa::pkcs1v15::SigningKey;
    use rsa::signature::{SignatureEncoding as _, Signer as _};
    use tokio::io::AsyncReadExt as _;
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;

    use crate::hash::sha256_hex;
    use crate::manifest::{
        APP_ID, AssetRef, ENVELOPE_FORMAT, FileEntry, MANIFEST_KIND, MANIFEST_SCHEMA, Manifest,
        STABLE_CHANNEL,
    };
    use crate::trust::MANIFEST_SIGNATURE_DOMAIN;

    fn test_key() -> RsaPrivateKey {
        RsaPrivateKey::new(&mut rand::rngs::OsRng, 2048).expect("RSA key")
    }

    fn manifest(version: &str, asset_bytes: &[u8], channel: &str) -> Manifest {
        Manifest {
            schema: MANIFEST_SCHEMA,
            kind: MANIFEST_KIND.to_owned(),
            app: APP_ID.to_owned(),
            channel: channel.to_owned(),
            version: version.to_owned(),
            tag: format!("V{version}"),
            published_at: None,
            min_updater_version: Some("2.270101.1".to_owned()),
            files: vec![FileEntry {
                path: "chiron-desktop.exe".to_owned(),
                size: 4,
                sha256: sha256_hex(b"exe!"),
            }],
            full: AssetRef {
                asset: "chiron-desktop-test.zip".to_owned(),
                size: asset_bytes.len() as u64,
                sha256: sha256_hex(asset_bytes),
            },
            deltas: vec![],
            installer: None,
            requires_installer: false,
            notes: Some("test notes".to_owned()),
        }
    }

    fn envelope(key: &RsaPrivateKey, payload: &[u8]) -> Vec<u8> {
        let signing = SigningKey::<Sha256>::new(key.clone());
        let mut signed = MANIFEST_SIGNATURE_DOMAIN.to_vec();
        signed.extend_from_slice(payload);
        let signature = signing.sign(&signed).to_bytes();
        serde_json::to_vec(&serde_json::json!({
            "format": ENVELOPE_FORMAT,
            "payload": STANDARD.encode(payload),
            "signature": STANDARD.encode(signature),
        }))
        .expect("envelope")
    }

    async fn server(routes: HashMap<String, Vec<u8>>) -> (String, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let routes = Arc::new(routes);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let routes = Arc::clone(&routes);
                tokio::spawn(async move {
                    let mut buffer = vec![0u8; 8192];
                    let read = stream.read(&mut buffer).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buffer[..read]);
                    let path = request
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (status, body) = match routes.get(path) {
                        Some(body) => ("200 OK", body.clone()),
                        None => ("404 Not Found", b"missing".to_vec()),
                    };
                    let mut response = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\nContent-Type: application/octet-stream\r\n\r\n",
                        body.len()
                    )
                    .into_bytes();
                    response.extend_from_slice(&body);
                    let _ = stream.write_all(&response).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (format!("http://{addr}"), handle)
    }

    fn source(base: &str) -> ReleaseSource {
        ReleaseSource::for_testing(
            format!("{base}/chiron-update.json"),
            format!("{base}/releases/download"),
            vec!["127.0.0.1".to_owned()],
        )
    }

    fn test_client(base: &str, current: &str, key: &RsaPrivateKey) -> UpdateClient {
        UpdateClient::with_source(
            current,
            source(base),
            vec![TrustAnchor::from_parts(
                "test-anchor",
                rsa::RsaPublicKey::from(key),
            )],
        )
        .expect("client")
    }

    #[tokio::test]
    async fn checks_available_update_then_downloads_and_verifies_asset() {
        let key = test_key();
        let asset_bytes = b"verified payload bytes".to_vec();
        let payload = serde_json::to_vec(&manifest("2.270101.2", &asset_bytes, STABLE_CHANNEL))
            .expect("payload");
        let mut routes = HashMap::new();
        routes.insert("/chiron-update.json".to_owned(), envelope(&key, &payload));
        routes.insert(
            "/releases/download/V2.270101.2/chiron-desktop-test.zip".to_owned(),
            asset_bytes.clone(),
        );
        let (base, handle) = server(routes).await;
        let client = test_client(&base, "2.270101.1", &key);
        let info = match client.check().await.expect("check") {
            CheckOutcome::Available(info) => info,
            other => panic!("expected available, got {other:?}"),
        };
        assert_eq!(info.latest.to_string(), "2.270101.2");
        assert_eq!(info.payload_sha256, sha256_hex(&payload));
        assert_eq!(info.notes(), Some("test notes"));

        let dest = tempfile::tempdir().expect("tempdir");
        let path = client
            .download_asset("V2.270101.2", &info.manifest.full, dest.path())
            .await
            .expect("download");
        assert_eq!(std::fs::read(&path).unwrap(), asset_bytes);
        assert!(!dest.path().join("chiron-desktop-test.zip.part").exists());
        handle.abort();
    }

    #[tokio::test]
    async fn rejects_tampered_manifest_and_tampered_asset_without_publishing_partial() {
        let key = test_key();
        let asset_bytes = b"the real payload".to_vec();
        let payload = serde_json::to_vec(&manifest("2.270101.2", &asset_bytes, STABLE_CHANNEL))
            .expect("payload");
        let envelope_bytes = envelope(&key, &payload);
        // Flip a signature bit rather than whitespace: the envelope remains
        // valid JSON/base64 but the signature must fail.
        let mut parsed: serde_json::Value = serde_json::from_slice(&envelope_bytes).unwrap();
        let mut signature = STANDARD
            .decode(parsed["signature"].as_str().unwrap())
            .unwrap();
        signature[0] ^= 0x01;
        parsed["signature"] = serde_json::Value::String(STANDARD.encode(signature));
        let tampered = serde_json::to_vec(&parsed).unwrap();
        let mut routes = HashMap::new();
        routes.insert("/chiron-update.json".to_owned(), tampered);
        let (base, handle) = server(routes).await;
        let client = test_client(&base, "2.270101.1", &key);
        assert!(matches!(client.check().await, Err(UpdateError::Signature)));
        handle.abort();

        let payload = serde_json::to_vec(&manifest("2.270101.2", &asset_bytes, STABLE_CHANNEL))
            .expect("payload");
        let mut routes = HashMap::new();
        routes.insert("/chiron-update.json".to_owned(), envelope(&key, &payload));
        routes.insert(
            "/releases/download/V2.270101.2/chiron-desktop-test.zip".to_owned(),
            b"tampered payload".to_vec(),
        );
        let (base, handle) = server(routes).await;
        let client = test_client(&base, "2.270101.1", &key);
        let CheckOutcome::Available(info) = client.check().await.expect("check") else {
            panic!("expected available");
        };
        let dest = tempfile::tempdir().expect("tempdir");
        let error = client
            .download_asset("V2.270101.2", &info.manifest.full, dest.path())
            .await
            .expect_err("download must fail");
        assert!(matches!(
            error,
            UpdateError::SizeMismatch { .. } | UpdateError::DigestMismatch { .. }
        ));
        assert!(!dest.path().join("chiron-desktop-test.zip").exists());
        assert!(!dest.path().join("chiron-desktop-test.zip.part").exists());
        handle.abort();
    }

    #[tokio::test]
    async fn same_or_older_versions_are_not_offered_and_bad_channels_are_rejected() {
        let key = test_key();
        let asset_bytes = b"payload".to_vec();
        let payload = serde_json::to_vec(&manifest("2.270101.2", &asset_bytes, STABLE_CHANNEL))
            .expect("payload");
        let mut routes = HashMap::new();
        routes.insert("/chiron-update.json".to_owned(), envelope(&key, &payload));
        let (base, handle) = server(routes).await;
        for current in ["2.270101.2", "2.270101.3"] {
            let client = test_client(&base, current, &key);
            assert!(matches!(
                client.check().await,
                Ok(CheckOutcome::UpToDate { .. })
            ));
        }
        handle.abort();

        let payload =
            serde_json::to_vec(&manifest("2.270101.2", &asset_bytes, "beta")).expect("payload");
        let mut routes = HashMap::new();
        routes.insert("/chiron-update.json".to_owned(), envelope(&key, &payload));
        let (base, handle) = server(routes).await;
        assert!(matches!(
            test_client(&base, "2.270101.1", &key).check().await,
            Err(UpdateError::UnsupportedChannel(_))
        ));
        handle.abort();

        let mut value = manifest("2.270101.2", &asset_bytes, STABLE_CHANNEL);
        value.min_updater_version = Some("2.270101.9".to_owned());
        let payload = serde_json::to_vec(&value).unwrap();
        let mut routes = HashMap::new();
        routes.insert("/chiron-update.json".to_owned(), envelope(&key, &payload));
        let (base, handle) = server(routes).await;
        assert!(matches!(
            test_client(&base, "2.270101.1", &key).check().await,
            Err(UpdateError::UpdaterTooOld { .. })
        ));
        handle.abort();
    }

    #[test]
    fn production_source_uses_only_the_pinned_github_release() {
        let source = ReleaseSource::chiron_stable();
        assert_eq!(source.manifest_url, PRODUCTION_MANIFEST_URL);
        assert!(
            source
                .manifest_url
                .starts_with("https://github.com/Athenavi/chiron/releases/")
        );
        assert_eq!(source.allowed_hosts.len(), 3);
        assert!(
            !source
                .allowed_hosts
                .iter()
                .any(|host| host == "example.com")
        );
        let client = UpdateClient::production("2.270101.1").expect("production client");
        assert_eq!(client.current_version.to_string(), "2.270101.1");
        assert_eq!(client.trust[0].cert_sha256().len(), 64);
    }
}
