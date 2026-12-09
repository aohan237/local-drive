use crate::auth::{build_basic_header, parse_www_authenticate, AuthChallenge, DigestState};
use crate::error::DufsError;
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, CONTROLS};
use reqwest::blocking::{Body, Client, RequestBuilder, Response};
use reqwest::header::{AUTHORIZATION, CONTENT_LENGTH, RANGE, WWW_AUTHENTICATE};
use reqwest::{Method, StatusCode};
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};
use url::Url;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const METADATA_TIMEOUT: Duration = Duration::from_secs(5);
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(300);
const CIRCUIT_OPEN_DURATION: Duration = Duration::from_secs(5);

/// Characters to percent-encode in individual URL path segments.
const PATH_SEGMENT_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}')
    .add(b'+');

#[derive(Debug, Clone)]
pub struct RemoteEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: SystemTime,
    pub etag: Option<String>,
}

#[derive(Debug, Clone)]
enum CachedAuth {
    None,
    Basic,
    Digest(DigestState),
}

#[derive(Debug, Default)]
struct CircuitBreaker {
    open_until: Option<Instant>,
    last_error: String,
}

impl CircuitBreaker {
    fn check(&self) -> Result<(), DufsError> {
        if let Some(until) = self.open_until {
            if Instant::now() < until {
                return Err(DufsError::Unavailable(self.last_error.clone()));
            }
        }
        Ok(())
    }

    fn record_success(&mut self) {
        self.open_until = None;
        self.last_error.clear();
    }

    fn record_network_failure(&mut self, err: &reqwest::Error) {
        if err.is_connect() || err.is_timeout() {
            self.open_until = Some(Instant::now() + CIRCUIT_OPEN_DURATION);
            self.last_error = err.to_string();
        }
    }
}

pub struct DufsClient {
    base_url: Url,
    base_path_prefix: String,
    username: String,
    password: String,
    anonymous: bool,
    http: Client,
    auth_state: Mutex<CachedAuth>,
    circuit: Mutex<CircuitBreaker>,
}

impl DufsClient {
    pub fn new(
        server_url: &str,
        username: Option<String>,
        password: Option<String>,
    ) -> Result<Self, DufsError> {
        let normalized = server_url.trim().trim_end_matches('/');
        let base_url = Url::parse(normalized)
            .map_err(|e| DufsError::Config(format!("无效的服务地址 '{}': {}", server_url, e)))?;

        let base_path_prefix = base_url.path().trim_end_matches('/').to_string();

        let http = Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(TRANSFER_TIMEOUT)
            .pool_max_idle_per_host(4)
            .no_proxy()
            .build()?;

        let user = username.unwrap_or_default();
        let pass = password.unwrap_or_default();
        let anonymous = user.is_empty();

        Ok(Self {
            base_url,
            base_path_prefix,
            username: user,
            password: pass,
            anonymous,
            http,
            auth_state: Mutex::new(CachedAuth::None),
            circuit: Mutex::new(CircuitBreaker::default()),
        })
    }

    /// Manually reset the fast-fail circuit breaker (e.g. on user refresh).
    pub fn reset_circuit(&self) {
        self.circuit.lock().unwrap().record_success();
    }

    pub fn base_url_str(&self) -> &str {
        self.base_url.as_str()
    }

    pub fn username(&self) -> &str {
        &self.username
    }

    pub fn is_anonymous(&self) -> bool {
        self.anonymous
    }

    /// Encode a logical remote path (e.g. "/docs/hello world.txt") into a URL path + full URL.
    fn build_url(&self, remote_path: &str, trailing_slash: bool) -> (String, String) {
        let clean = remote_path.trim_matches('/');
        let mut encoded_path = self.base_path_prefix.clone();
        if !clean.is_empty() {
            for seg in clean.split('/') {
                if seg.is_empty() {
                    continue;
                }
                encoded_path.push('/');
                encoded_path.push_str(&utf8_percent_encode(seg, PATH_SEGMENT_ENCODE_SET).to_string());
            }
        }
        if encoded_path.is_empty() || trailing_slash {
            if !encoded_path.ends_with('/') {
                encoded_path.push('/');
            }
        }

        let origin = format!(
            "{}://{}{}",
            self.base_url.scheme(),
            self.base_url.host_str().unwrap_or_default(),
            self.base_url
                .port()
                .map(|p| format!(":{}", p))
                .unwrap_or_default()
        );
        let full_url = format!("{}{}", origin, encoded_path);
        (encoded_path, full_url)
    }

    fn current_auth_header(&self, method: &str, uri_path: &str) -> Option<String> {
        if self.anonymous {
            return None;
        }
        let mut guard = self.auth_state.lock().unwrap();
        match &mut *guard {
            CachedAuth::None => None,
            CachedAuth::Basic => Some(build_basic_header(&self.username, &self.password)),
            CachedAuth::Digest(state) => {
                Some(state.build_header(&self.username, &self.password, method, uri_path))
            }
        }
    }

    fn update_auth_from_response(&self, resp: &Response) -> bool {
        if self.anonymous {
            return false;
        }
        let mut chosen: Option<AuthChallenge> = None;
        for val in resp.headers().get_all(WWW_AUTHENTICATE) {
            if let Ok(s) = val.to_str() {
                if let Some(ch) = parse_www_authenticate(s) {
                    // Prefer Digest if both Basic and Digest are advertised
                    let is_digest = matches!(ch, AuthChallenge::Digest(_));
                    chosen = Some(ch);
                    if is_digest {
                        break;
                    }
                }
            }
        }

        let Some(challenge) = chosen else {
            return false;
        };

        let mut guard = self.auth_state.lock().unwrap();
        match challenge {
            AuthChallenge::Basic { .. } => {
                *guard = CachedAuth::Basic;
            }
            AuthChallenge::Digest(d) => {
                *guard = CachedAuth::Digest(DigestState::new(d));
            }
        }
        true
    }

    fn execute_with_auth<F>(
        &self,
        method: Method,
        remote_path: &str,
        trailing_slash: bool,
        timeout: Duration,
        mut configure: F,
    ) -> Result<Response, DufsError>
    where
        F: FnMut(RequestBuilder) -> Result<RequestBuilder, DufsError>,
    {
        // Fast-fail if the server recently timed out / refused connection
        self.circuit.lock().unwrap().check()?;

        let (uri_path, full_url) = self.build_url(remote_path, trailing_slash);
        let method_str = method.as_str().to_string();

        // First attempt (with cached auth if available)
        let mut req = self.http.request(method.clone(), &full_url).timeout(timeout);
        if let Some(auth_val) = self.current_auth_header(&method_str, &uri_path) {
            req = req.header(AUTHORIZATION, auth_val);
        }
        req = configure(req)?;
        let resp = match req.send() {
            Ok(r) => {
                self.circuit.lock().unwrap().record_success();
                r
            }
            Err(e) => {
                self.circuit.lock().unwrap().record_network_failure(&e);
                return Err(DufsError::Network(e));
            }
        };

        if resp.status() == StatusCode::UNAUTHORIZED {
            if self.update_auth_from_response(&resp) {
                let mut retry_req = self.http.request(method, &full_url).timeout(timeout);
                if let Some(auth_val) = self.current_auth_header(&method_str, &uri_path) {
                    retry_req = retry_req.header(AUTHORIZATION, auth_val);
                }
                retry_req = configure(retry_req)?;
                let retry_resp = match retry_req.send() {
                    Ok(r) => r,
                    Err(e) => {
                        self.circuit.lock().unwrap().record_network_failure(&e);
                        return Err(DufsError::Network(e));
                    }
                };
                if retry_resp.status() == StatusCode::UNAUTHORIZED {
                    return Err(DufsError::Unauthorized);
                }
                return Ok(retry_resp);
            }
            return Err(DufsError::Unauthorized);
        }

        Ok(resp)
    }

    fn map_error_status(status: StatusCode, path: &str) -> DufsError {
        match status {
            StatusCode::UNAUTHORIZED => DufsError::Unauthorized,
            StatusCode::FORBIDDEN => DufsError::Forbidden(path.to_string()),
            StatusCode::NOT_FOUND => DufsError::NotFound(path.to_string()),
            StatusCode::CONFLICT | StatusCode::PRECONDITION_FAILED => {
                DufsError::Conflict(path.to_string())
            }
            StatusCode::METHOD_NOT_ALLOWED => DufsError::MethodNotAllowed(path.to_string()),
            other => DufsError::HttpStatus {
                status: other.as_u16(),
                message: format!("path={}", path),
            },
        }
    }

    /// Test connectivity and authentication against the root directory.
    pub fn test_connection(&self) -> Result<(), DufsError> {
        let _ = self.stat("/")?;
        Ok(())
    }

    /// Fetch metadata for a single path via WebDAV PROPFIND Depth: 0.
    pub fn stat(&self, remote_path: &str) -> Result<RemoteEntry, DufsError> {
        let method = Method::from_bytes(b"PROPFIND").unwrap();
        let resp = self.execute_with_auth(method, remote_path, false, METADATA_TIMEOUT, |req| {
            Ok(req.header("Depth", "0"))
        })?;

        if !resp.status().is_success() && resp.status().as_u16() != 207 {
            return Err(Self::map_error_status(resp.status(), remote_path));
        }

        let xml = resp.text()?;
        let entries = self.parse_multistatus(&xml)?;
        entries
            .into_iter()
            .next()
            .ok_or_else(|| DufsError::NotFound(remote_path.to_string()))
    }

    /// List children of a directory via WebDAV PROPFIND Depth: 1.
    pub fn list_dir(&self, remote_path: &str) -> Result<Vec<RemoteEntry>, DufsError> {
        let method = Method::from_bytes(b"PROPFIND").unwrap();
        let resp = self.execute_with_auth(method, remote_path, true, METADATA_TIMEOUT, |req| {
            Ok(req.header("Depth", "1"))
        })?;

        if !resp.status().is_success() && resp.status().as_u16() != 207 {
            return Err(Self::map_error_status(resp.status(), remote_path));
        }

        let xml = resp.text()?;
        let normalized_dir = normalize_logical_path(remote_path);
        let all = self.parse_multistatus(&xml)?;

        Ok(all
            .into_iter()
            .filter(|e| e.path != normalized_dir)
            .collect())
    }

    /// Read a byte range of a remote file.
    pub fn read_range(&self, remote_path: &str, offset: u64, len: u64) -> Result<Vec<u8>, DufsError> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let end = offset.saturating_add(len - 1);
        let range_header = format!("bytes={}-{}", offset, end);

        let resp =
            self.execute_with_auth(Method::GET, remote_path, false, TRANSFER_TIMEOUT, |req| {
                Ok(req.header(RANGE, &range_header))
            })?;

        match resp.status() {
            StatusCode::PARTIAL_CONTENT => Ok(resp.bytes()?.to_vec()),
            StatusCode::OK => {
                let all = resp.bytes()?;
                let start = offset as usize;
                if start >= all.len() {
                    Ok(Vec::new())
                } else {
                    let slice_end = (start + len as usize).min(all.len());
                    Ok(all[start..slice_end].to_vec())
                }
            }
            StatusCode::RANGE_NOT_SATISFIABLE => Ok(Vec::new()),
            other => Err(Self::map_error_status(other, remote_path)),
        }
    }

    /// Download entire remote file into a writer.
    pub fn download_to_writer(
        &self,
        remote_path: &str,
        writer: &mut impl Write,
    ) -> Result<u64, DufsError> {
        let mut resp =
            self.execute_with_auth(Method::GET, remote_path, false, TRANSFER_TIMEOUT, Ok)?;
        if !resp.status().is_success() {
            return Err(Self::map_error_status(resp.status(), remote_path));
        }
        let n = std::io::copy(&mut resp, writer)?;
        Ok(n)
    }

    /// Upload bytes to remote path via HTTP PUT (with automatic delete-then-retry on overwrite conflicts).
    pub fn upload_bytes(&self, remote_path: &str, data: Vec<u8>) -> Result<(), DufsError> {
        let resp =
            self.execute_with_auth(Method::PUT, remote_path, false, TRANSFER_TIMEOUT, |req| {
                Ok(req.body(data.clone()))
            })?;

        if resp.status().is_success() {
            return Ok(());
        }

        // Some dufs / WebDAV configs reject overwriting an existing file via PUT; delete and retry once.
        if matches!(
            resp.status(),
            StatusCode::CONFLICT
                | StatusCode::PRECONDITION_FAILED
                | StatusCode::FORBIDDEN
                | StatusCode::BAD_REQUEST
        ) && self.delete(remote_path).is_ok()
        {
            let retry =
                self.execute_with_auth(Method::PUT, remote_path, false, TRANSFER_TIMEOUT, |req| {
                    Ok(req.body(data.clone()))
                })?;
            if retry.status().is_success() {
                return Ok(());
            }
            return Err(Self::map_error_status(retry.status(), remote_path));
        }

        Err(Self::map_error_status(resp.status(), remote_path))
    }

    /// Stream-upload a local file to remote path via HTTP PUT (with automatic delete-then-retry on overwrite conflicts).
    pub fn upload_file(&self, remote_path: &str, local_path: &Path) -> Result<(), DufsError> {
        let resp =
            self.execute_with_auth(Method::PUT, remote_path, false, TRANSFER_TIMEOUT, |req| {
                let file = File::open(local_path)?;
                let len = file.metadata()?.len();
                Ok(req.header(CONTENT_LENGTH, len).body(Body::sized(file, len)))
            })?;

        if resp.status().is_success() {
            return Ok(());
        }

        if matches!(
            resp.status(),
            StatusCode::CONFLICT
                | StatusCode::PRECONDITION_FAILED
                | StatusCode::FORBIDDEN
                | StatusCode::BAD_REQUEST
        ) && self.delete(remote_path).is_ok()
        {
            let retry =
                self.execute_with_auth(Method::PUT, remote_path, false, TRANSFER_TIMEOUT, |req| {
                    let file = File::open(local_path)?;
                    let len = file.metadata()?.len();
                    Ok(req.header(CONTENT_LENGTH, len).body(Body::sized(file, len)))
                })?;
            if retry.status().is_success() {
                return Ok(());
            }
            return Err(Self::map_error_status(retry.status(), remote_path));
        }

        Err(Self::map_error_status(resp.status(), remote_path))
    }

    /// Create a remote directory via WebDAV MKCOL.
    pub fn mkdir(&self, remote_path: &str) -> Result<(), DufsError> {
        let method = Method::from_bytes(b"MKCOL").unwrap();
        let resp = self.execute_with_auth(method, remote_path, true, METADATA_TIMEOUT, Ok)?;

        if !resp.status().is_success() {
            return Err(Self::map_error_status(resp.status(), remote_path));
        }
        Ok(())
    }

    /// Delete a remote file or directory via HTTP DELETE.
    pub fn delete(&self, remote_path: &str) -> Result<(), DufsError> {
        let resp =
            self.execute_with_auth(Method::DELETE, remote_path, false, METADATA_TIMEOUT, Ok)?;

        if !resp.status().is_success() {
            return Err(Self::map_error_status(resp.status(), remote_path));
        }
        Ok(())
    }

    /// Move or rename a remote file or directory via WebDAV MOVE.
    pub fn move_entry(
        &self,
        from_path: &str,
        to_path: &str,
        overwrite: bool,
    ) -> Result<(), DufsError> {
        let (_, dest_url) = self.build_url(to_path, false);
        let method = Method::from_bytes(b"MOVE").unwrap();
        let overwrite_val = if overwrite { "T" } else { "F" };

        let resp = self.execute_with_auth(method.clone(), from_path, false, METADATA_TIMEOUT, |req| {
            Ok(req
                .header("Destination", &dest_url)
                .header("Overwrite", overwrite_val))
        })?;

        if resp.status().is_success() {
            return Ok(());
        }

        // If destination already exists and server refused overwrite MOVE, delete destination first and retry
        if overwrite
            && matches!(
                resp.status(),
                StatusCode::CONFLICT
                    | StatusCode::PRECONDITION_FAILED
                    | StatusCode::FORBIDDEN
                    | StatusCode::BAD_REQUEST
            )
            && self.delete(to_path).is_ok()
        {
            let retry =
                self.execute_with_auth(method, from_path, false, METADATA_TIMEOUT, |req| {
                    Ok(req
                        .header("Destination", &dest_url)
                        .header("Overwrite", overwrite_val))
                })?;
            if retry.status().is_success() {
                return Ok(());
            }
            return Err(Self::map_error_status(retry.status(), from_path));
        }

        Err(Self::map_error_status(resp.status(), from_path))
    }

    fn parse_multistatus(&self, xml: &str) -> Result<Vec<RemoteEntry>, DufsError> {
        let doc = roxmltree::Document::parse(xml)
            .map_err(|e| DufsError::XmlParse(e.to_string()))?;

        let mut entries = Vec::new();
        for node in doc.descendants().filter(|n| n.tag_name().name() == "response") {
            let href = match node
                .children()
                .find(|n| n.tag_name().name() == "href")
                .and_then(|n| n.text())
            {
                Some(h) => h.trim(),
                None => continue,
            };

            let decoded = percent_decode_str(href).decode_utf8_lossy().to_string();
            let raw_path = if let Ok(u) = Url::parse(&decoded) {
                u.path().to_string()
            } else {
                decoded
            };

            let stripped = if !self.base_path_prefix.is_empty()
                && raw_path.starts_with(&self.base_path_prefix)
            {
                &raw_path[self.base_path_prefix.len()..]
            } else {
                &raw_path
            };
            let logical_path = normalize_logical_path(stripped);

            let mut is_dir = href.ends_with('/');
            let mut size: u64 = 0;
            let mut modified = SystemTime::UNIX_EPOCH;
            let mut etag = None;

            if let Some(prop) = node
                .descendants()
                .find(|n| n.tag_name().name() == "prop")
            {
                for child in prop.children().filter(|n| n.is_element()) {
                    match child.tag_name().name() {
                        "resourcetype" => {
                            if child
                                .children()
                                .any(|c| c.tag_name().name() == "collection")
                            {
                                is_dir = true;
                            }
                        }
                        "getcontentlength" => {
                            if let Some(t) = child.text() {
                                size = t.trim().parse::<u64>().unwrap_or(0);
                            }
                        }
                        "getlastmodified" => {
                            if let Some(t) = child.text() {
                                if let Some(st) = parse_webdav_time(t.trim()) {
                                    modified = st;
                                }
                            }
                        }
                        "getetag" => {
                            if let Some(t) = child.text() {
                                etag = Some(t.trim().trim_matches('"').to_string());
                            }
                        }
                        _ => {}
                    }
                }
            }

            let name = if logical_path == "/" {
                "/".to_string()
            } else {
                logical_path
                    .rsplit('/')
                    .next()
                    .unwrap_or("")
                    .to_string()
            };

            entries.push(RemoteEntry {
                name,
                path: logical_path,
                is_dir,
                size,
                modified,
                etag,
            });
        }

        Ok(entries)
    }
}

pub fn normalize_logical_path(path: &str) -> String {
    let trimmed = path.trim_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", trimmed)
    }
}

fn parse_webdav_time(s: &str) -> Option<SystemTime> {
    if let Ok(st) = httpdate::parse_http_date(s) {
        return Some(st);
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(s) {
        return Some(SystemTime::from(dt));
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(SystemTime::from(dt));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_webdav_multistatus() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
        <D:multistatus xmlns:D="DAV:">
          <D:response>
            <D:href>/</D:href>
            <D:propstat>
              <D:prop>
                <D:resourcetype><D:collection/></D:resourcetype>
                <D:getlastmodified>Mon, 07 Dec 2026 07:56:09 GMT</D:getlastmodified>
              </D:prop>
              <D:status>HTTP/1.1 200 OK</D:status>
            </D:propstat>
          </D:response>
          <D:response>
            <D:href>/%E6%B5%8B%E8%AF%95%20file.txt</D:href>
            <D:propstat>
              <D:prop>
                <D:resourcetype/>
                <D:getcontentlength>1234</D:getcontentlength>
                <D:getlastmodified>Mon, 07 Dec 2026 07:56:09 GMT</D:getlastmodified>
                <D:getetag>"abc123"</D:getetag>
              </D:prop>
              <D:status>HTTP/1.1 200 OK</D:status>
            </D:propstat>
          </D:response>
        </D:multistatus>"#;

        let client = DufsClient::new("http://10.64.144.233:5000", None, None).unwrap();
        let entries = client.parse_multistatus(xml).unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries[0].is_dir);
        assert_eq!(entries[0].path, "/");
        assert!(!entries[1].is_dir);
        assert_eq!(entries[1].name, "测试 file.txt");
        assert_eq!(entries[1].path, "/测试 file.txt");
        assert_eq!(entries[1].size, 1234);
        assert_eq!(entries[1].etag.as_deref(), Some("abc123"));
    }
}
