use std::collections::{HashMap, VecDeque};
use std::fs::Metadata;
use std::io::{ErrorKind, SeekFrom};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use tokio::fs::{self, File, OpenOptions};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::Semaphore;
use tokio_util::io::ReaderStream;

use crate::auth;

pub const UPLOAD_CHUNK_SIZE: u64 = 4 * 1024 * 1024;
const DOWNLOAD_BUF_SIZE: usize = 64 * 1024;
const MAX_CONCURRENT_UPLOADS: usize = 16;
const UPLOAD_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const SEARCH_MAX_RESULTS: usize = 200;
const SEARCH_MAX_VISITED: usize = 20_000;
const SEARCH_TIMEOUT: Duration = Duration::from_secs(3);
const SEARCH_EXCLUDED_DIRS: &[&str] = &[".git", "node_modules", ".cache", "target"];

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    received_bytes: Option<u64>,
}

impl ApiError {
    fn new(status: StatusCode, code: &'static str) -> Self {
        Self {
            status,
            code,
            received_bytes: None,
        }
    }

    fn offset_mismatch(received_bytes: u64) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code: "offset_mismatch",
            received_bytes: Some(received_bytes),
        }
    }

    fn from_io(err: &std::io::Error) -> Self {
        if err.raw_os_error() == Some(28) {
            return Self::new(StatusCode::INSUFFICIENT_STORAGE, "no_space");
        }
        match err.kind() {
            ErrorKind::NotFound => Self::new(StatusCode::NOT_FOUND, "not_found"),
            ErrorKind::PermissionDenied => Self::new(StatusCode::FORBIDDEN, "permission_denied"),
            ErrorKind::AlreadyExists => Self::new(StatusCode::CONFLICT, "already_exists"),
            ErrorKind::DirectoryNotEmpty => Self::new(StatusCode::CONFLICT, "directory_not_empty"),
            _ => Self::new(StatusCode::INTERNAL_SERVER_ERROR, "io_error"),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = if let Some(received) = self.received_bytes {
            serde_json::json!({ "error": self.code, "received_bytes": received })
        } else {
            serde_json::json!({ "error": self.code })
        };
        (
            self.status,
            [(header::CONTENT_TYPE, "application/json")],
            body.to_string(),
        )
            .into_response()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UploadId(String);

impl UploadId {
    pub fn parse(raw: &str) -> Result<Self, ApiError> {
        if raw.len() == 32 && raw.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            Ok(Self(raw.to_owned()))
        } else {
            Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_upload_id"))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

pub struct FileService {
    home_root: PathBuf,
    uploads_dir: PathBuf,
    denied_paths: Vec<PathBuf>,
    upload_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    search_semaphore: Arc<Semaphore>,
}

#[derive(Debug, Serialize)]
pub struct DirEntryItem {
    pub name: String,
    pub kind: &'static str,
    pub size: u64,
    pub mtime_ms: u64,
    pub is_symlink: bool,
}

#[derive(Debug, Serialize)]
pub struct ListResponse {
    pub path: String,
    pub entries: Vec<DirEntryItem>,
}

#[derive(Debug, Serialize)]
pub struct SearchMatch {
    pub path: String,
    pub name: String,
    pub kind: &'static str,
    pub size: u64,
    pub mtime_ms: u64,
}

#[derive(Debug, Serialize)]
pub struct SearchResponse {
    pub matches: Vec<SearchMatch>,
    pub truncated: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InitUploadRequest {
    #[serde(default)]
    pub dest_dir: String,
    pub filename: String,
    pub total_size: u64,
}

#[derive(Debug, Serialize)]
pub struct InitUploadResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chunk_size: Option<u64>,
    pub completed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub final_path: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct UploadStatusResponse {
    pub id: String,
    pub received_bytes: u64,
    pub total_size: u64,
}

#[derive(Debug, Serialize)]
pub struct PatchUploadResponse {
    pub received_bytes: u64,
    pub completed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub final_path: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct UploadMeta {
    dest_dir: String,
    filename: String,
    total_size: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MkdirRequest {
    pub path: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenameRequest {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeleteRequest {
    pub path: String,
    #[serde(default)]
    pub recursive: bool,
}

impl FileService {
    pub fn from_env() -> Result<Self> {
        let home = std::env::var_os("HOME").context("HOME environment variable must be set")?;
        let home_root = std::fs::canonicalize(PathBuf::from(home))
            .context("failed to canonicalize HOME directory")?;
        let uploads_dir = home_root.join(".cache").join("weftdesk").join("uploads");
        let mut denied = vec![
            home_root.join(".config").join("weftdesk"),
            home_root.join(".cache").join("weftdesk"),
            home_root.join(".ssh"),
            home_root.join(".gnupg"),
        ];
        if let Some(cfg_dir) =
            auth::config_path("auth.json").and_then(|p| p.parent().map(Path::to_path_buf))
            && cfg_dir.starts_with(&home_root)
            && !denied.contains(&cfg_dir)
        {
            denied.push(cfg_dir);
        }
        Ok(Self::new(home_root, uploads_dir, denied))
    }

    fn new(home_root: PathBuf, uploads_dir: PathBuf, denied_paths: Vec<PathBuf>) -> Self {
        Self {
            home_root,
            uploads_dir,
            denied_paths,
            upload_locks: Mutex::new(HashMap::new()),
            search_semaphore: Arc::new(Semaphore::new(2)),
        }
    }

    fn is_denied(&self, path: &Path) -> bool {
        self.denied_paths
            .iter()
            .any(|d| path == d || path.starts_with(d))
    }

    fn is_home_or_denied_ancestor(&self, path: &Path) -> bool {
        if path == self.home_root {
            return true;
        }
        self.denied_paths.iter().any(|d| d.starts_with(path))
    }

    fn relative_display(&self, abs: &Path) -> String {
        abs.strip_prefix(&self.home_root)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    fn parse_rel_components(raw: &str) -> Result<Vec<String>, ApiError> {
        if raw.contains('\0') || raw.contains('\\') {
            return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_path"));
        }
        let trimmed = raw.trim_start_matches('/');
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for comp in Path::new(trimmed).components() {
            match comp {
                Component::Normal(s) => {
                    let s = s
                        .to_str()
                        .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "invalid_path"))?;
                    out.push(s.to_owned());
                }
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_path"));
                }
            }
        }
        Ok(out)
    }

    fn validate_leaf_name(name: &str) -> Result<String, ApiError> {
        if name.is_empty() || name.contains('\0') || name.contains('/') || name.contains('\\') {
            return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_name"));
        }
        let mut comps = Path::new(name).components();
        match (comps.next(), comps.next()) {
            (Some(Component::Normal(s)), None) => s
                .to_str()
                .map(ToOwned::to_owned)
                .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "invalid_name")),
            _ => Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_name")),
        }
    }

    async fn resolve_read_path(&self, raw: &str) -> Result<PathBuf, ApiError> {
        let comps = Self::parse_rel_components(raw)?;
        let mut candidate = self.home_root.clone();
        for c in comps {
            candidate.push(c);
        }
        let canonical = fs::canonicalize(&candidate)
            .await
            .map_err(|e| ApiError::from_io(&e))?;
        if !canonical.starts_with(&self.home_root) || self.is_denied(&canonical) {
            return Err(ApiError::new(StatusCode::FORBIDDEN, "forbidden_path"));
        }
        Ok(canonical)
    }

    async fn resolve_mutation_path(&self, raw: &str) -> Result<PathBuf, ApiError> {
        let comps = Self::parse_rel_components(raw)?;
        let Some((leaf, parent_comps)) = comps.split_last() else {
            return Err(ApiError::new(StatusCode::FORBIDDEN, "forbidden_path"));
        };
        let leaf = Self::validate_leaf_name(leaf)?;
        let mut parent = self.home_root.clone();
        for c in parent_comps {
            parent.push(c);
        }
        let canonical_parent = fs::canonicalize(&parent)
            .await
            .map_err(|e| ApiError::from_io(&e))?;
        if !canonical_parent.starts_with(&self.home_root) || self.is_denied(&canonical_parent) {
            return Err(ApiError::new(StatusCode::FORBIDDEN, "forbidden_path"));
        }
        let resolved = canonical_parent.join(leaf);
        if self.is_denied(&resolved) {
            return Err(ApiError::new(StatusCode::FORBIDDEN, "forbidden_path"));
        }
        Ok(resolved)
    }

    pub async fn list_dir(&self, raw_path: &str) -> Result<ListResponse, ApiError> {
        let dir = self.resolve_read_path(raw_path).await?;
        let mut rd = fs::read_dir(&dir)
            .await
            .map_err(|e| ApiError::from_io(&e))?;
        let mut entries = Vec::new();
        while let Some(entry) = rd.next_entry().await.map_err(|e| ApiError::from_io(&e))? {
            let entry_path = entry.path();
            if self.is_denied(&entry_path) {
                continue;
            }
            let Ok(sym_meta) = fs::symlink_metadata(&entry_path).await else {
                continue;
            };
            let is_symlink = sym_meta.file_type().is_symlink();
            let meta = if is_symlink {
                match fs::canonicalize(&entry_path).await {
                    Ok(target)
                        if target.starts_with(&self.home_root) && !self.is_denied(&target) =>
                    {
                        fs::metadata(&target).await.unwrap_or(sym_meta)
                    }
                    _ => sym_meta,
                }
            } else {
                sym_meta
            };
            let kind = if meta.is_dir() {
                "dir"
            } else if meta.is_file() {
                "file"
            } else {
                "other"
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            entries.push(DirEntryItem {
                name,
                kind,
                size: if meta.is_file() { meta.len() } else { 0 },
                mtime_ms: mtime_millis(&meta),
                is_symlink,
            });
        }
        entries.sort_by(|a, b| {
            let dir_ord = (b.kind == "dir").cmp(&(a.kind == "dir"));
            dir_ord.then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        Ok(ListResponse {
            path: self.relative_display(&dir),
            entries,
        })
    }

    pub async fn search_dir(
        &self,
        raw_path: &str,
        query: &str,
        include_hidden: bool,
    ) -> Result<SearchResponse, ApiError> {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return Err(ApiError::new(StatusCode::BAD_REQUEST, "empty_query"));
        }
        let start_dir = self.resolve_read_path(raw_path).await?;
        let _permit = self
            .search_semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "search_unavailable"))?;

        let home_root = self.home_root.clone();
        let denied = self.denied_paths.clone();

        tokio::task::spawn_blocking(move || {
            let deadline = Instant::now() + SEARCH_TIMEOUT;
            let mut queue = VecDeque::new();
            queue.push_back(start_dir);
            let mut matches = Vec::new();
            let mut visited = 0usize;
            let mut truncated = false;

            while let Some(dir) = queue.pop_front() {
                if Instant::now() >= deadline {
                    truncated = true;
                    break;
                }
                let Ok(rd) = std::fs::read_dir(&dir) else {
                    continue;
                };
                for entry in rd.flatten() {
                    if Instant::now() >= deadline
                        || visited >= SEARCH_MAX_VISITED
                        || matches.len() >= SEARCH_MAX_RESULTS
                    {
                        truncated = true;
                        break;
                    }
                    visited += 1;
                    let path = entry.path();
                    if denied.iter().any(|d| path == *d || path.starts_with(d)) {
                        continue;
                    }
                    let Ok(meta) = std::fs::symlink_metadata(&path) else {
                        continue;
                    };
                    if meta.file_type().is_symlink() {
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let is_dir = meta.is_dir();
                    if is_dir
                        && !include_hidden
                        && (name.starts_with('.') || SEARCH_EXCLUDED_DIRS.contains(&name.as_str()))
                    {
                        continue;
                    }
                    if name.to_lowercase().contains(&needle) {
                        let rel = path
                            .strip_prefix(&home_root)
                            .map(|p| p.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        matches.push(SearchMatch {
                            path: rel,
                            name,
                            kind: if is_dir {
                                "dir"
                            } else if meta.is_file() {
                                "file"
                            } else {
                                "other"
                            },
                            size: if meta.is_file() { meta.len() } else { 0 },
                            mtime_ms: mtime_millis(&meta),
                        });
                    }
                    if is_dir {
                        queue.push_back(path);
                    }
                }
                if truncated {
                    break;
                }
            }
            SearchResponse { matches, truncated }
        })
        .await
        .map_err(|_| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "search_failed"))
    }

    pub async fn download_file(
        &self,
        raw_path: &str,
        req_headers: &HeaderMap,
        head_only: bool,
    ) -> Result<Response, ApiError> {
        let path = self.resolve_read_path(raw_path).await?;
        let meta = fs::metadata(&path)
            .await
            .map_err(|e| ApiError::from_io(&e))?;
        if !meta.file_type().is_file() {
            return Err(ApiError::new(StatusCode::BAD_REQUEST, "not_a_regular_file"));
        }

        let total = meta.len();
        let etag = format!("\"{}-{}-{}\"", meta.ino(), total, mtime_nanos(&meta));
        let filename = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("download");
        let disposition = build_content_disposition(filename);

        let use_range = req_headers
            .get(header::IF_RANGE)
            .and_then(|v| v.to_str().ok())
            .is_none_or(|ir| ir.trim() == etag);

        let range_spec = if use_range {
            req_headers
                .get(header::RANGE)
                .and_then(|v| v.to_str().ok())
                .map(|r| parse_single_range(r, total))
        } else {
            None
        };

        let (status, start, len, content_range) = match range_spec {
            None | Some(RangeParse::Ignore) => (StatusCode::OK, 0, total, None),
            Some(RangeParse::Unsatisfiable) => {
                let mut res = Response::new(Body::empty());
                *res.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
                let h = res.headers_mut();
                if let Ok(v) = HeaderValue::from_str(&format!("bytes */{total}")) {
                    h.insert(header::CONTENT_RANGE, v);
                }
                return Ok(res);
            }
            Some(RangeParse::Valid(s, e)) => (
                StatusCode::PARTIAL_CONTENT,
                s,
                e - s + 1,
                Some(format!("bytes {s}-{e}/{total}")),
            ),
        };

        let body = if head_only {
            Body::empty()
        } else {
            let mut file = File::open(&path).await.map_err(|e| ApiError::from_io(&e))?;
            if start > 0 {
                file.seek(SeekFrom::Start(start))
                    .await
                    .map_err(|e| ApiError::from_io(&e))?;
            }
            let stream = ReaderStream::with_capacity(file.take(len), DOWNLOAD_BUF_SIZE);
            Body::from_stream(stream)
        };

        let mut res = Response::new(body);
        *res.status_mut() = status;
        let h = res.headers_mut();
        h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        h.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );
        h.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        h.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static("sandbox"),
        );
        if let Ok(v) = HeaderValue::from_str(&etag) {
            h.insert(header::ETAG, v);
        }
        if let Ok(v) = HeaderValue::from_str(&len.to_string()) {
            h.insert(header::CONTENT_LENGTH, v);
        }
        if let Ok(v) = HeaderValue::from_str(&disposition) {
            h.insert(header::CONTENT_DISPOSITION, v);
        }
        if let Some(cr) = content_range
            && let Ok(v) = HeaderValue::from_str(&cr)
        {
            h.insert(header::CONTENT_RANGE, v);
        }
        Ok(res)
    }

    pub async fn sweep_stale_uploads(&self) {
        let Ok(mut rd) = fs::read_dir(&self.uploads_dir).await else {
            return;
        };
        let now = SystemTime::now();
        while let Ok(Some(entry)) = rd.next_entry().await {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("part") {
                continue;
            }
            let Ok(meta) = entry.metadata().await else {
                continue;
            };
            let Ok(modified) = meta.modified() else {
                continue;
            };
            if now.duration_since(modified).unwrap_or_default() > UPLOAD_TTL {
                let _ = fs::remove_file(&path).await;
                let _ = fs::remove_file(path.with_extension("json")).await;
            }
        }
    }

    async fn ensure_uploads_dir(&self) -> Result<(), ApiError> {
        fs::create_dir_all(&self.uploads_dir)
            .await
            .map_err(|e| ApiError::from_io(&e))?;
        let _ =
            fs::set_permissions(&self.uploads_dir, std::fs::Permissions::from_mode(0o700)).await;
        Ok(())
    }

    async fn count_active_uploads(&self) -> usize {
        let Ok(mut rd) = fs::read_dir(&self.uploads_dir).await else {
            return 0;
        };
        let mut count = 0;
        while let Ok(Some(entry)) = rd.next_entry().await {
            if entry.path().extension().and_then(|e| e.to_str()) == Some("json") {
                count += 1;
            }
        }
        count
    }

    fn upload_lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self
            .upload_locks
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        map.entry(id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn remove_upload_lock(&self, id: &str) {
        let mut map = self
            .upload_locks
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        map.remove(id);
    }

    pub async fn init_upload(
        &self,
        req: InitUploadRequest,
    ) -> Result<(StatusCode, InitUploadResponse), ApiError> {
        self.sweep_stale_uploads().await;
        let dest_dir = self.resolve_read_path(&req.dest_dir).await?;
        let dest_meta = fs::metadata(&dest_dir)
            .await
            .map_err(|e| ApiError::from_io(&e))?;
        if !dest_meta.is_dir() {
            return Err(ApiError::new(StatusCode::BAD_REQUEST, "not_a_directory"));
        }
        let filename = Self::validate_leaf_name(&req.filename)?;
        if self.is_denied(&dest_dir.join(&filename)) {
            return Err(ApiError::new(StatusCode::FORBIDDEN, "forbidden_path"));
        }

        if req.total_size == 0 {
            let final_abs = unique_dest_path(&dest_dir, &filename).await;
            File::create(&final_abs)
                .await
                .map_err(|e| ApiError::from_io(&e))?;
            return Ok((
                StatusCode::CREATED,
                InitUploadResponse {
                    id: None,
                    chunk_size: None,
                    completed: true,
                    final_path: Some(self.relative_display(&final_abs)),
                },
            ));
        }

        self.ensure_uploads_dir().await?;
        if self.count_active_uploads().await >= MAX_CONCURRENT_UPLOADS {
            return Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_uploads",
            ));
        }

        let id = generate_upload_id()?;
        let part_path = self.uploads_dir.join(format!("{id}.part"));
        let meta_path = self.uploads_dir.join(format!("{id}.json"));
        let meta = UploadMeta {
            dest_dir: self.relative_display(&dest_dir),
            filename,
            total_size: req.total_size,
        };
        let json = serde_json::to_vec(&meta)
            .map_err(|_| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "serialize_error"))?;

        File::create(&part_path)
            .await
            .map_err(|e| ApiError::from_io(&e))?;
        fs::write(&meta_path, json)
            .await
            .map_err(|e| ApiError::from_io(&e))?;

        Ok((
            StatusCode::CREATED,
            InitUploadResponse {
                id: Some(id),
                chunk_size: Some(UPLOAD_CHUNK_SIZE),
                completed: false,
                final_path: None,
            },
        ))
    }

    pub async fn get_upload_status(&self, id: &UploadId) -> Result<UploadStatusResponse, ApiError> {
        let id_str = id.as_str();
        let meta = self.read_upload_meta(id_str).await?;
        let part_path = self.uploads_dir.join(format!("{id_str}.part"));
        let part_meta = fs::metadata(&part_path)
            .await
            .map_err(|e| ApiError::from_io(&e))?;
        Ok(UploadStatusResponse {
            id: id_str.to_owned(),
            received_bytes: part_meta.len(),
            total_size: meta.total_size,
        })
    }

    pub async fn patch_upload_chunk(
        &self,
        id: &UploadId,
        offset: u64,
        chunk: Bytes,
    ) -> Result<PatchUploadResponse, ApiError> {
        let id_str = id.as_str();
        let lock = self.upload_lock(id_str);
        let _guard = lock.lock().await;

        let meta = self.read_upload_meta(id_str).await?;
        let part_path = self.uploads_dir.join(format!("{id_str}.part"));
        let meta_path = self.uploads_dir.join(format!("{id_str}.json"));

        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&part_path)
            .await
            .map_err(|e| ApiError::from_io(&e))?;
        let current_len = file
            .metadata()
            .await
            .map_err(|e| ApiError::from_io(&e))?
            .len();

        if offset != current_len {
            return Err(ApiError::offset_mismatch(current_len));
        }
        let chunk_len = u64::try_from(chunk.len())
            .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "chunk_overflow"))?;
        let new_len = current_len
            .checked_add(chunk_len)
            .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "chunk_overflow"))?;
        if new_len > meta.total_size {
            return Err(ApiError::new(StatusCode::BAD_REQUEST, "chunk_overflow"));
        }

        file.set_len(offset)
            .await
            .map_err(|e| ApiError::from_io(&e))?;
        file.seek(SeekFrom::Start(offset))
            .await
            .map_err(|e| ApiError::from_io(&e))?;
        file.write_all(&chunk)
            .await
            .map_err(|e| ApiError::from_io(&e))?;
        file.flush().await.map_err(|e| ApiError::from_io(&e))?;
        drop(file);

        if new_len < meta.total_size {
            return Ok(PatchUploadResponse {
                received_bytes: new_len,
                completed: false,
                final_path: None,
            });
        }

        // Re-validate destination at finalization.
        let dest_dir = self.resolve_read_path(&meta.dest_dir).await?;
        let filename = Self::validate_leaf_name(&meta.filename)?;
        if self.is_denied(&dest_dir.join(&filename)) {
            return Err(ApiError::new(StatusCode::FORBIDDEN, "forbidden_path"));
        }
        let final_abs = unique_dest_path(&dest_dir, &filename).await;
        move_file_with_exdev_fallback(&part_path, &final_abs).await?;
        let _ = fs::remove_file(&meta_path).await;
        self.remove_upload_lock(id_str);

        Ok(PatchUploadResponse {
            received_bytes: new_len,
            completed: true,
            final_path: Some(self.relative_display(&final_abs)),
        })
    }

    pub async fn delete_upload(&self, id: &UploadId) -> Result<StatusCode, ApiError> {
        let id_str = id.as_str();
        let lock = self.upload_lock(id_str);
        let _guard = lock.lock().await;

        let part_path = self.uploads_dir.join(format!("{id_str}.part"));
        let meta_path = self.uploads_dir.join(format!("{id_str}.json"));
        let existed = fs::try_exists(&part_path).await.unwrap_or(false)
            || fs::try_exists(&meta_path).await.unwrap_or(false);
        let _ = fs::remove_file(&part_path).await;
        let _ = fs::remove_file(&meta_path).await;
        self.remove_upload_lock(id_str);

        if existed {
            Ok(StatusCode::NO_CONTENT)
        } else {
            Err(ApiError::new(StatusCode::NOT_FOUND, "not_found"))
        }
    }

    async fn read_upload_meta(&self, id: &str) -> Result<UploadMeta, ApiError> {
        let meta_path = self.uploads_dir.join(format!("{id}.json"));
        let raw = fs::read(&meta_path)
            .await
            .map_err(|e| ApiError::from_io(&e))?;
        serde_json::from_slice(&raw)
            .map_err(|_| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "corrupt_upload_meta"))
    }

    pub async fn mkdir(&self, req: MkdirRequest) -> Result<StatusCode, ApiError> {
        let target = self.resolve_mutation_path(&req.path).await?;
        fs::create_dir(&target)
            .await
            .map_err(|e| ApiError::from_io(&e))?;
        Ok(StatusCode::NO_CONTENT)
    }

    pub async fn rename_entry(&self, req: RenameRequest) -> Result<StatusCode, ApiError> {
        let from = self.resolve_mutation_path(&req.from).await?;
        if self.is_home_or_denied_ancestor(&from) {
            return Err(ApiError::new(StatusCode::FORBIDDEN, "forbidden_path"));
        }
        let to = self.resolve_mutation_path(&req.to).await?;
        if self.is_home_or_denied_ancestor(&to) {
            return Err(ApiError::new(StatusCode::FORBIDDEN, "forbidden_path"));
        }
        fs::symlink_metadata(&from)
            .await
            .map_err(|e| ApiError::from_io(&e))?;
        if fs::symlink_metadata(&to).await.is_ok() {
            return Err(ApiError::new(StatusCode::CONFLICT, "already_exists"));
        }
        fs::rename(&from, &to)
            .await
            .map_err(|e| ApiError::from_io(&e))?;
        Ok(StatusCode::NO_CONTENT)
    }

    pub async fn delete_entry(&self, req: DeleteRequest) -> Result<StatusCode, ApiError> {
        let target = self.resolve_mutation_path(&req.path).await?;
        if self.is_home_or_denied_ancestor(&target) {
            return Err(ApiError::new(StatusCode::FORBIDDEN, "forbidden_path"));
        }
        let meta = fs::symlink_metadata(&target)
            .await
            .map_err(|e| ApiError::from_io(&e))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            fs::remove_file(&target)
                .await
                .map_err(|e| ApiError::from_io(&e))?;
            return Ok(StatusCode::NO_CONTENT);
        }
        match fs::remove_dir(&target).await {
            Ok(()) => Ok(StatusCode::NO_CONTENT),
            Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty => {
                if req.recursive {
                    fs::remove_dir_all(&target)
                        .await
                        .map_err(|err| ApiError::from_io(&err))?;
                    Ok(StatusCode::NO_CONTENT)
                } else {
                    Err(ApiError::new(StatusCode::CONFLICT, "directory_not_empty"))
                }
            }
            Err(e) => Err(ApiError::from_io(&e)),
        }
    }
}

async fn move_file_with_exdev_fallback(src: &Path, dst: &Path) -> Result<(), ApiError> {
    match fs::rename(src, dst).await {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(18) => {
            // EXDEV: cross-device link; stream-copy to hidden temp file in destination dir then rename.
            let parent = dst
                .parent()
                .ok_or_else(|| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "io_error"))?;
            let tmp_name = format!(".weftdesk-tmp-{}", generate_upload_id()?);
            let tmp_path = parent.join(tmp_name);
            let copy_res = fs::copy(src, &tmp_path).await;
            if let Err(err) = copy_res {
                let _ = fs::remove_file(&tmp_path).await;
                return Err(ApiError::from_io(&err));
            }
            if let Err(err) = fs::rename(&tmp_path, dst).await {
                let _ = fs::remove_file(&tmp_path).await;
                return Err(ApiError::from_io(&err));
            }
            let _ = fs::remove_file(src).await;
            Ok(())
        }
        Err(e) => Err(ApiError::from_io(&e)),
    }
}

async fn unique_dest_path(dest_dir: &Path, filename: &str) -> PathBuf {
    let first = dest_dir.join(filename);
    if !fs::try_exists(&first).await.unwrap_or(false) {
        return first;
    }
    let path = Path::new(filename);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(filename);
    let ext = path.extension().and_then(|e| e.to_str());
    for n in 1u32..=10_000 {
        let candidate_name = match ext {
            Some(e) if !stem.is_empty() => format!("{stem} ({n}).{e}"),
            _ => format!("{filename} ({n})"),
        };
        let candidate = dest_dir.join(candidate_name);
        if !fs::try_exists(&candidate).await.unwrap_or(false) {
            return candidate;
        }
    }
    first
}

fn generate_upload_id() -> Result<String, ApiError> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|_| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "rng_error"))?;
    let mut hex = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    Ok(hex)
}

#[derive(Debug, PartialEq, Eq)]
enum RangeParse {
    Valid(u64, u64),
    Unsatisfiable,
    Ignore,
}

fn parse_single_range(header_val: &str, total: u64) -> RangeParse {
    let Some(spec) = header_val.trim().strip_prefix("bytes=") else {
        return RangeParse::Ignore;
    };
    if spec.contains(',') {
        return RangeParse::Ignore;
    }
    if total == 0 {
        return RangeParse::Unsatisfiable;
    }
    let Some((start_str, end_str)) = spec.split_once('-') else {
        return RangeParse::Unsatisfiable;
    };
    if start_str.is_empty() {
        let Ok(suffix) = end_str.parse::<u64>() else {
            return RangeParse::Unsatisfiable;
        };
        if suffix == 0 {
            return RangeParse::Unsatisfiable;
        }
        let start = total.saturating_sub(suffix);
        return RangeParse::Valid(start, total - 1);
    }
    let Ok(start) = start_str.parse::<u64>() else {
        return RangeParse::Unsatisfiable;
    };
    if start >= total {
        return RangeParse::Unsatisfiable;
    }
    if end_str.is_empty() {
        return RangeParse::Valid(start, total - 1);
    }
    let Ok(end) = end_str.parse::<u64>() else {
        return RangeParse::Unsatisfiable;
    };
    if end < start {
        return RangeParse::Unsatisfiable;
    }
    RangeParse::Valid(start, end.min(total - 1))
}

fn build_content_disposition(filename: &str) -> String {
    let ascii_fallback: String = filename
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut encoded = String::new();
    for &b in filename.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(b));
        } else {
            use std::fmt::Write as _;
            let _ = write!(encoded, "%{b:02X}");
        }
    }
    format!("attachment; filename=\"{ascii_fallback}\"; filename*=UTF-8''{encoded}")
}

fn mtime_millis(meta: &Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

fn mtime_nanos(meta: &Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_service() -> (PathBuf, FileService) {
        let suffix = generate_upload_id().unwrap();
        let root = std::env::temp_dir().join(format!("weftdesk-files-test-{suffix}"));
        std::fs::create_dir_all(root.join(".config/weftdesk")).unwrap();
        std::fs::create_dir_all(root.join(".cache/weftdesk/uploads")).unwrap();
        std::fs::create_dir_all(root.join(".ssh")).unwrap();
        std::fs::create_dir_all(root.join(".gnupg")).unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let uploads = root.join(".cache/weftdesk/uploads");
        let denied = vec![
            root.join(".config/weftdesk"),
            root.join(".cache/weftdesk"),
            root.join(".ssh"),
            root.join(".gnupg"),
        ];
        (root.clone(), FileService::new(root, uploads, denied))
    }

    #[test]
    fn range_parsing_covers_standard_and_edge_cases() {
        assert_eq!(
            parse_single_range("bytes=0-99", 1000),
            RangeParse::Valid(0, 99)
        );
        assert_eq!(
            parse_single_range("bytes=100-", 1000),
            RangeParse::Valid(100, 999)
        );
        assert_eq!(
            parse_single_range("bytes=-50", 1000),
            RangeParse::Valid(950, 999)
        );
        assert_eq!(
            parse_single_range("bytes=0-10, 20-30", 1000),
            RangeParse::Ignore
        );
        assert_eq!(
            parse_single_range("bytes=1000-", 1000),
            RangeParse::Unsatisfiable
        );
        assert_eq!(
            parse_single_range("bytes=0-0", 0),
            RangeParse::Unsatisfiable
        );
    }

    #[tokio::test]
    async fn denylist_and_ancestor_protection_block_sensitive_paths() {
        let (root, svc) = test_service();
        assert_eq!(
            svc.list_dir(".ssh").await.unwrap_err().status,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            svc.list_dir(".config/weftdesk").await.unwrap_err().status,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            svc.list_dir(".cache/weftdesk").await.unwrap_err().status,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            svc.list_dir("../etc").await.unwrap_err().status,
            StatusCode::BAD_REQUEST
        );

        let del_cfg = svc
            .delete_entry(DeleteRequest {
                path: ".config".into(),
                recursive: true,
            })
            .await
            .unwrap_err();
        assert_eq!(del_cfg.status, StatusCode::FORBIDDEN);

        let del_cache = svc
            .delete_entry(DeleteRequest {
                path: ".cache".into(),
                recursive: true,
            })
            .await
            .unwrap_err();
        assert_eq!(del_cache.status, StatusCode::FORBIDDEN);

        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn resumable_upload_lifecycle_and_collision_rename() {
        let (root, svc) = test_service();
        std::fs::create_dir_all(root.join("Downloads")).unwrap();
        std::fs::write(root.join("Downloads/data.bin"), b"existing").unwrap();

        let (status, init) = svc
            .init_upload(InitUploadRequest {
                dest_dir: "Downloads".into(),
                filename: "data.bin".into(),
                total_size: 10,
            })
            .await
            .unwrap();
        assert_eq!(status, StatusCode::CREATED);
        let id = UploadId::parse(&init.id.unwrap()).unwrap();

        let p1 = svc
            .patch_upload_chunk(&id, 0, Bytes::from_static(b"hello"))
            .await
            .unwrap();
        assert_eq!(p1.received_bytes, 5);
        assert!(!p1.completed);

        let mismatch = svc
            .patch_upload_chunk(&id, 0, Bytes::from_static(b"hello"))
            .await
            .unwrap_err();
        assert_eq!(mismatch.status, StatusCode::CONFLICT);
        assert_eq!(mismatch.received_bytes, Some(5));

        let status_res = svc.get_upload_status(&id).await.unwrap();
        assert_eq!(status_res.received_bytes, 5);

        let p2 = svc
            .patch_upload_chunk(&id, 5, Bytes::from_static(b"world"))
            .await
            .unwrap();
        assert!(p2.completed);
        assert_eq!(p2.final_path.as_deref(), Some("Downloads/data (1).bin"));
        assert_eq!(
            std::fs::read(root.join("Downloads/data (1).bin")).unwrap(),
            b"helloworld"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn non_empty_folder_delete_requires_recursive_flag() {
        let (root, svc) = test_service();
        svc.mkdir(MkdirRequest {
            path: "proj".into(),
        })
        .await
        .unwrap();
        std::fs::write(root.join("proj/a.txt"), b"hi").unwrap();

        let err = svc
            .delete_entry(DeleteRequest {
                path: "proj".into(),
                recursive: false,
            })
            .await
            .unwrap_err();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert_eq!(err.code, "directory_not_empty");

        let ok = svc
            .delete_entry(DeleteRequest {
                path: "proj".into(),
                recursive: true,
            })
            .await
            .unwrap();
        assert_eq!(ok, StatusCode::NO_CONTENT);
        assert!(!root.join("proj").exists());

        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn search_skips_excluded_dirs_by_default() {
        let (root, svc) = test_service();
        std::fs::create_dir_all(root.join("repo/node_modules")).unwrap();
        std::fs::write(root.join("repo/node_modules/needle.js"), b"x").unwrap();
        std::fs::write(root.join("repo/needle.rs"), b"y").unwrap();

        let r1 = svc.search_dir("", "needle", false).await.unwrap();
        assert_eq!(r1.matches.len(), 1);
        assert_eq!(r1.matches[0].name, "needle.rs");

        let r2 = svc.search_dir("", "needle", true).await.unwrap();
        assert_eq!(r2.matches.len(), 2);

        let _ = std::fs::remove_dir_all(root);
    }
}
