//! file_saving.rs
//!
//! Multipart file saving for `water_http`.
//!
//! ```ignore
//! let roles = FileSavingRoles::new()
//!     .with(FileSavingRole::builder("avatar").images().sub_dir("avatars").required().max_mb(5))
//!     .with(FileSavingRole::builder("cv").pdf().optional())
//!     .with(FileSavingRole::builder("intro").videos().max_mb(200).name("intro.mp4"))
//!     .shared(); // Rc<RefCell<FileSavingRoles>>
//!
//! // inside the multipart chunk handler:
//! save_files(&field, data, &roles, last_chunk).await;
//!
//! // after the body is finished:
//! match roles.borrow().validate() {
//!     Ok(files) => { /* Vec<SavedFile> */ }
//!     Err(errors) => { /* Vec<String> */ rollback(&roles).await; }
//! }
//! ```
//!
//! Never hold `roles.borrow()` across `save_files(..).await`, or the internal
//! `borrow_mut()` will panic.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use tokio::io::AsyncWriteExt;
use water_http::http::request::MultiPartFormDataField;

/// Root folder for every upload. Change it once, everything follows.
pub const DEFAULT_STORAGE_PATH: &str = "storage";

static FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// The type you create once per request and pass to `save_files`.
pub type SharedRoles = Rc<RefCell<FileSavingRoles>>;

// ════════════════════════ FileKind ════════════════════════

/// A ready-made category: which MIME types it accepts and which folder it uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Image,
    Video,
    Audio,
    Pdf,
    Document,
    Archive,
    Text,
    Any,
}

impl FileKind {
    pub fn mime_patterns(&self) -> &'static [&'static str] {
        match self {
            FileKind::Image => &["image/*"],
            FileKind::Video => &["video/*"],
            FileKind::Audio => &["audio/*"],
            FileKind::Pdf => &["application/pdf"],
            FileKind::Document => &[
                "application/pdf",
                "application/msword",
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                "application/vnd.ms-excel",
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
                "application/vnd.ms-powerpoint",
                "application/vnd.openxmlformats-officedocument.presentationml.presentation",
                "application/vnd.oasis.opendocument.text",
                "application/vnd.oasis.opendocument.spreadsheet",
                "application/vnd.oasis.opendocument.presentation",
                "text/plain",
                "text/csv",
            ],
            FileKind::Archive => &[
                "application/zip",
                "application/x-zip-compressed",
                "application/vnd.rar",
                "application/x-rar-compressed",
                "application/x-7z-compressed",
                "application/gzip",
                "application/x-tar",
            ],
            FileKind::Text => &["text/*", "application/json"],
            FileKind::Any => &[],
        }
    }

    /// Default sub folder under `DEFAULT_STORAGE_PATH`.
    pub fn folder(&self) -> &'static str {
        match self {
            FileKind::Image => "images",
            FileKind::Video => "videos",
            FileKind::Audio => "audio",
            FileKind::Pdf => "pdf",
            FileKind::Document => "documents",
            FileKind::Archive => "archives",
            FileKind::Text => "text",
            FileKind::Any => "files",
        }
    }

    pub fn default_dir(&self) -> PathBuf {
        PathBuf::from(DEFAULT_STORAGE_PATH).join(self.folder())
    }
}

// ════════════════════════ Naming ════════════════════════

#[derive(Debug, Clone)]
pub enum NamingStrategy {
    /// `<nanos>_<counter>.<ext>`
    Random,
    /// Always this exact name (sanitized). Extension is NOT added automatically.
    Fixed(String),
    /// `<prefix>_<nanos>_<counter>.<ext>`
    Prefixed(String),
}

// ════════════════════════ RoleState / SavedFile ════════════════════════

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleState {
    /// Nothing received for this field yet.
    Pending,
    /// Chunks are being written.
    Saving,
    /// Fully saved.
    Done,
    /// Rejected or failed.
    Failed,
}

#[derive(Debug, Clone)]
pub struct SavedFile {
    pub field_name: String,
    pub path: PathBuf,
    pub size: u64,
}

// ════════════════════════ FileSavingRole ════════════════════════

#[derive(Debug, Clone)]
pub struct FileSavingRole {
    field_name: String,
    allowed_types: Vec<String>, // "image/png" or "image/*"; empty = allow all
    denied_types: Vec<String>,
    required: bool,
    directory: PathBuf,
    naming: NamingStrategy,
    min_size: Option<u64>,
    max_size: Option<u64>,
    overwrite: bool,
    cleanup_on_error: bool,

    // runtime state
    saved_path: Option<PathBuf>,
    content_type: Option<String>,
    bytes_written: u64,
    started: bool,
    done: bool,
    error: Option<String>,
}

enum Step {
    Skip,
    Write { path: PathBuf, first: bool },
    Abort(Option<PathBuf>),
}

impl FileSavingRole {
    pub fn builder(field_name: impl Into<String>) -> FileSavingRoleBuilder {
        FileSavingRoleBuilder::new(field_name)
    }

    // ---- getters ----
    pub fn field_name(&self) -> &str { &self.field_name }
    pub fn is_required(&self) -> bool { self.required }
    pub fn is_done(&self) -> bool { self.done }
    pub fn has_error(&self) -> bool { self.error.is_some() }
    pub fn error(&self) -> Option<&str> { self.error.as_deref() }
    pub fn saved_path(&self) -> Option<&Path> { self.saved_path.as_deref() }
    pub fn directory(&self) -> &Path { &self.directory }
    pub fn bytes_written(&self) -> u64 { self.bytes_written }
    pub fn content_type(&self) -> Option<&str> { self.content_type.as_deref() }
    pub fn allowed_types(&self) -> &[String] { &self.allowed_types }

    /// File name only (no directory) of the saved file.
    pub fn saved_file_name(&self) -> Option<String> {
        self.saved_path
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
    }

    pub fn state(&self) -> RoleState {
        if self.error.is_some() { RoleState::Failed }
        else if self.done { RoleState::Done }
        else if self.started || self.bytes_written > 0 { RoleState::Saving }
        else { RoleState::Pending }
    }

    /// No error, and (if required) the file was fully saved.
    pub fn is_satisfied(&self) -> bool {
        self.error.is_none() && (!self.required || self.done)
    }

    /// The finished file, if this role completed successfully.
    pub fn saved_file(&self) -> Option<SavedFile> {
        if !self.done || self.error.is_some() { return None; }
        self.saved_path.clone().map(|path| SavedFile {
            field_name: self.field_name.clone(),
            path,
            size: self.bytes_written,
        })
    }

    /// Forget runtime state (does not delete files).
    pub fn reset(&mut self) {
        self.saved_path = None;
        self.content_type = None;
        self.bytes_written = 0;
        self.started = false;
        self.done = false;
        self.error = None;
    }

    // ---- internals ----
    fn accepts(&self, ct: &str) -> bool {
        if self.denied_types.iter().any(|p| mime_matches(p, ct)) {
            return false;
        }
        self.allowed_types.is_empty() || self.allowed_types.iter().any(|p| mime_matches(p, ct))
    }

    fn make_path(&self, ct: &str) -> PathBuf {
        let unique = || {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let n = FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
            format!("{nanos}_{n}")
        };
        let ext = mime_to_ext(ct);
        let name = match &self.naming {
            NamingStrategy::Random => format!("{}.{ext}", unique()),
            NamingStrategy::Prefixed(p) => format!("{}_{}.{ext}", sanitize_name(p), unique()),
            NamingStrategy::Fixed(n) => sanitize_name(n),
        };
        self.directory.join(name)
    }

    /// Marks the role failed. Returns a partial file that should be deleted.
    fn fail(&mut self, msg: impl Into<String>) -> Option<PathBuf> {
        self.error = Some(msg.into());
        self.done = false;
        if !self.started {
            self.saved_path = None;
            return None;
        }
        if self.cleanup_on_error {
            self.started = false;
            self.saved_path.take()
        } else {
            None
        }
    }

    fn begin_chunk(&mut self, ct: &str, len: usize) -> Step {
        if self.done || self.error.is_some() { return Step::Skip; }

        let first = self.saved_path.is_none();
        if first {
            if !self.accepts(ct) {
                let msg = format!(
                    "invalid file type for '{}': supported {:?}, incoming {:?}",
                    self.field_name, self.allowed_types, ct
                );
                return Step::Abort(self.fail(msg));
            }
            self.content_type = Some(ct.to_string());
            self.saved_path = Some(self.make_path(ct));
        }

        self.bytes_written += len as u64;
        if let Some(max) = self.max_size {
            if self.bytes_written > max {
                let msg = format!("file '{}' is too large: max {max} bytes", self.field_name);
                return Step::Abort(self.fail(msg));
            }
        }

        match self.saved_path.clone() {
            Some(path) => Step::Write { path, first },
            None => Step::Skip,
        }
    }

    /// Returns a path to delete if the chunk failed or the file is invalid.
    fn finish_chunk(&mut self, result: Result<(), String>, last_chunk: bool) -> Option<PathBuf> {
        if let Err(e) = result {
            return self.fail(e);
        }
        self.started = true;
        if last_chunk {
            if let Some(min) = self.min_size {
                if self.bytes_written < min {
                    let msg = format!("file '{}' is too small: min {min} bytes", self.field_name);
                    return self.fail(msg);
                }
            }
            self.done = true;
        }
        None
    }
}

// Quick creation: FileSavingRole::from("avatar") -> optional, accepts anything
impl From<&str> for FileSavingRole {
    fn from(name: &str) -> Self { FileSavingRole::builder(name).build() }
}
impl From<String> for FileSavingRole {
    fn from(name: String) -> Self { FileSavingRole::builder(name).build() }
}

// ════════════════════════ Builder ════════════════════════

#[derive(Debug, Clone)]
pub struct FileSavingRoleBuilder {
    role: FileSavingRole,
}

impl FileSavingRoleBuilder {
    pub fn new(field_name: impl Into<String>) -> Self {
        Self {
            role: FileSavingRole {
                field_name: field_name.into(),
                allowed_types: Vec::new(),
                denied_types: Vec::new(),
                required: false,
                directory: PathBuf::from(DEFAULT_STORAGE_PATH),
                naming: NamingStrategy::Random,
                min_size: None,
                max_size: None,
                overwrite: true,
                cleanup_on_error: true,
                saved_path: None,
                content_type: None,
                bytes_written: 0,
                started: false,
                done: false,
                error: None,
            },
        }
    }

    // ---------- content types ----------

    /// `.allow("image/png")` or `.allow(["image/png", "image/jpeg"])`. Supports `image/*`.
    pub fn allow<I, S>(mut self, types: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.role
            .allowed_types
            .extend(types.into_iter().map(|s| s.into().to_ascii_lowercase()));
        self
    }

    /// Reject these types even if they match an allowed pattern.
    pub fn deny<I, S>(mut self, types: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.role
            .denied_types
            .extend(types.into_iter().map(|s| s.into().to_ascii_lowercase()));
        self
    }

    /// Allow a ready-made kind AND point the directory to its folder.
    pub fn kind(self, kind: FileKind) -> Self {
        self.allow(kind.mime_patterns().iter().copied())
            .dir(kind.default_dir())
    }

    // ---------- type shortcuts (each also sets its own folder) ----------

    /// image/*  -> storage/images
    pub fn images(self) -> Self { self.kind(FileKind::Image) }
    /// video/*  -> storage/videos
    pub fn videos(self) -> Self { self.kind(FileKind::Video) }
    /// audio/*  -> storage/audio
    pub fn audio(self) -> Self { self.kind(FileKind::Audio) }
    /// application/pdf -> storage/pdf
    pub fn pdf(self) -> Self { self.kind(FileKind::Pdf) }
    /// pdf, word, excel, powerpoint, odf, txt, csv -> storage/documents
    pub fn documents(self) -> Self { self.kind(FileKind::Document) }
    /// zip, rar, 7z, gz, tar -> storage/archives
    pub fn archives(self) -> Self { self.kind(FileKind::Archive) }
    /// text/*, json -> storage/text
    pub fn text(self) -> Self { self.kind(FileKind::Text) }
    /// any type -> storage/files
    pub fn any(self) -> Self { self.kind(FileKind::Any) }

    // ---------- required ----------

    pub fn required(mut self) -> Self { self.role.required = true; self }
    pub fn optional(mut self) -> Self { self.role.required = false; self }
    pub fn set_required(mut self, required: bool) -> Self { self.role.required = required; self }

    // ---------- location ----------

    /// Full folder path (replaces whatever a shortcut set).
    pub fn dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.role.directory = dir.into();
        self
    }

    /// Append a folder to the current one:
    /// `.images().sub_dir("avatars")` -> storage/images/avatars
    pub fn sub_dir(mut self, sub: impl AsRef<Path>) -> Self {
        let clean = sanitize_relative(sub.as_ref());
        self.role.directory = self.role.directory.join(clean);
        self
    }

    // ---------- naming ----------

    /// Fixed file name (include the extension yourself).
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.role.naming = NamingStrategy::Fixed(name.into());
        self
    }

    /// Random unique name with a prefix: `avatar_<nanos>_<n>.png`
    pub fn prefix(mut self, prefix: impl Into<String>) -> Self {
        self.role.naming = NamingStrategy::Prefixed(prefix.into());
        self
    }

    /// Random unique name (default).
    pub fn random_name(mut self) -> Self {
        self.role.naming = NamingStrategy::Random;
        self
    }

    /// Replace an existing file with the same name (default: true).
    /// When false and the file exists, the upload fails.
    pub fn overwrite(mut self, overwrite: bool) -> Self {
        self.role.overwrite = overwrite;
        self
    }

    // ---------- size ----------

    pub fn max_bytes(mut self, bytes: u64) -> Self { self.role.max_size = Some(bytes); self }
    pub fn max_kb(self, kb: u64) -> Self { self.max_bytes(kb * 1024) }
    pub fn max_mb(self, mb: u64) -> Self { self.max_bytes(mb * 1024 * 1024) }
    pub fn max_gb(self, gb: u64) -> Self { self.max_bytes(gb * 1024 * 1024 * 1024) }

    pub fn min_bytes(mut self, bytes: u64) -> Self { self.role.min_size = Some(bytes); self }
    pub fn min_kb(self, kb: u64) -> Self { self.min_bytes(kb * 1024) }

    // ---------- behavior ----------

    /// Delete the partial file when a failure happens (default: true).
    pub fn cleanup_on_error(mut self, cleanup: bool) -> Self {
        self.role.cleanup_on_error = cleanup;
        self
    }

    pub fn build(self) -> FileSavingRole { self.role }
}

// Pass a builder anywhere a role is expected (no .build() needed)
impl From<FileSavingRoleBuilder> for FileSavingRole {
    fn from(b: FileSavingRoleBuilder) -> Self { b.build() }
}

// ════════════════════════ FileSavingRoles ════════════════════════

#[derive(Debug, Clone, Default)]
pub struct FileSavingRoles {
    items: Vec<FileSavingRole>,
}

impl FileSavingRoles {
    pub fn new() -> Self { Self::default() }

    /// Accepts a role, a builder, or a &str / String.
    pub fn with(mut self, role: impl Into<FileSavingRole>) -> Self {
        self.items.push(role.into());
        self
    }

    pub fn with_all<I, R>(mut self, roles: I) -> Self
    where
        I: IntoIterator<Item = R>,
        R: Into<FileSavingRole>,
    {
        self.items.extend(roles.into_iter().map(Into::into));
        self
    }

    pub fn add(&mut self, role: impl Into<FileSavingRole>) -> &mut Self {
        self.items.push(role.into());
        self
    }

    /// Wrap in `Rc<RefCell<..>>`.
    pub fn shared(self) -> SharedRoles { Rc::new(RefCell::new(self)) }

    // ---- lookup ----
    pub fn len(&self) -> usize { self.items.len() }
    pub fn is_empty(&self) -> bool { self.items.is_empty() }
    pub fn iter(&self) -> impl Iterator<Item = &FileSavingRole> { self.items.iter() }
    pub fn contains(&self, field_name: &str) -> bool { self.get(field_name).is_some() }

    pub fn get(&self, field_name: &str) -> Option<&FileSavingRole> {
        self.items.iter().find(|r| r.field_name == field_name)
    }

    pub fn get_mut(&mut self, field_name: &str) -> Option<&mut FileSavingRole> {
        self.items.iter_mut().find(|r| r.field_name == field_name)
    }

    pub fn state_of(&self, field_name: &str) -> Option<RoleState> {
        self.get(field_name).map(|r| r.state())
    }

    pub fn path_of(&self, field_name: &str) -> Option<PathBuf> {
        self.get(field_name).and_then(|r| r.saved_path.clone())
    }

    /// Path as a String (handy for storing in a database).
    pub fn path_string_of(&self, field_name: &str) -> Option<String> {
        self.path_of(field_name).map(|p| p.to_string_lossy().replace('\\', "/"))
    }

    pub fn file_name_of(&self, field_name: &str) -> Option<String> {
        self.get(field_name).and_then(|r| r.saved_file_name())
    }

    pub fn error_of(&self, field_name: &str) -> Option<&str> {
        self.get(field_name).and_then(|r| r.error())
    }

    pub fn is_done(&self, field_name: &str) -> bool {
        self.get(field_name).map(|r| r.done).unwrap_or(false)
    }

    // ---- results ----

    pub fn all_satisfied(&self) -> bool {
        self.items.iter().all(|r| r.is_satisfied())
    }

    pub fn has_errors(&self) -> bool {
        self.items.iter().any(|r| r.error.is_some())
    }

    /// (field_name, error message) for every failed role.
    pub fn errors(&self) -> Vec<(String, String)> {
        self.items
            .iter()
            .filter_map(|r| r.error.clone().map(|e| (r.field_name.clone(), e)))
            .collect()
    }

    pub fn missing_required(&self) -> Vec<String> {
        self.items
            .iter()
            .filter(|r| r.required && !r.done && r.error.is_none())
            .map(|r| r.field_name.clone())
            .collect()
    }

    /// Every file that finished successfully.
    pub fn saved_files(&self) -> Vec<SavedFile> {
        self.items.iter().filter_map(|r| r.saved_file()).collect()
    }

    /// One call to check everything: Ok(saved files) or Err(all messages).
    pub fn validate(&self) -> Result<Vec<SavedFile>, Vec<String>> {
        let mut problems: Vec<String> = self.errors().into_iter().map(|(_, e)| e).collect();
        problems.extend(
            self.missing_required()
                .into_iter()
                .map(|f| format!("required file '{f}' is missing")),
        );
        if problems.is_empty() { Ok(self.saved_files()) } else { Err(problems) }
    }

    /// Forget runtime state of every role (does not delete files).
    pub fn reset(&mut self) {
        self.items.iter_mut().for_each(|r| r.reset());
    }
}

impl From<Vec<FileSavingRole>> for FileSavingRoles {
    fn from(items: Vec<FileSavingRole>) -> Self { Self { items } }
}

impl From<FileSavingRole> for FileSavingRoles {
    fn from(role: FileSavingRole) -> Self { Self { items: vec![role] } }
}

impl FromIterator<FileSavingRole> for FileSavingRoles {
    fn from_iter<T: IntoIterator<Item = FileSavingRole>>(iter: T) -> Self {
        Self { items: iter.into_iter().collect() }
    }
}

// ════════════════════════ Saving ════════════════════════

pub async fn save_files(
    field: &MultiPartFormDataField<'_>,
    data: &[u8],
    roles: &SharedRoles,
    last_chunk: bool,
) {
    let Some(field_name) = field.content_disposition_name() else { return };
    let Some(raw_type) = field.content_type() else { return };
    let content_type = normalize_mime(&String::from_utf8_lossy(raw_type));

    // 1) validate + decide path (borrow dropped before any .await)
    let step = {
        let mut guard = roles.borrow_mut();
        match guard.items.iter_mut().find(|r| r.field_name == field_name) {
            None => Step::Skip,
            Some(role) => role.begin_chunk(&content_type, data.len()),
        }
    };

    let (path, first, overwrite) = match step {
        Step::Skip => return,
        Step::Abort(cleanup) => {
            if let Some(p) = cleanup { let _ = tokio::fs::remove_file(p).await; }
            return;
        }
        Step::Write { path, first } => {
            let overwrite = roles
                .borrow()
                .get(field_name.as_ref())
                .map(|r| r.overwrite)
                .unwrap_or(true);
            (path, first, overwrite)
        }
    };

    // 2) write to disk (no borrow held)
    let result = write_chunk(&path, data, first, overwrite).await;

    // 3) update state
    let cleanup = {
        let mut guard = roles.borrow_mut();
        guard
            .items
            .iter_mut()
            .find(|r| r.field_name == field_name)
            .and_then(|role| role.finish_chunk(result, last_chunk))
    };
    if let Some(p) = cleanup {
        let _ = tokio::fs::remove_file(p).await;
    } 
}

/// Delete every file that was saved (or partially saved) and reset all roles.
/// Use it when the request as a whole failed validation.
pub async fn rollback(roles: &SharedRoles) {
    let paths: Vec<PathBuf> = roles
        .borrow()
        .items
        .iter()
        .filter(|r| r.started || r.done)
        .filter_map(|r| r.saved_path.clone())
        .collect();
    for p in paths {
        let _ = tokio::fs::remove_file(p).await;
    }
    roles.borrow_mut().reset();
}

async fn write_chunk(path: &Path, data: &[u8], first: bool, overwrite: bool) -> Result<(), String> {
    if first {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("failed to create directory {}: {e:?}", parent.display()))?;
        }
        if !overwrite && tokio::fs::try_exists(path).await.unwrap_or(false) {
            return Err(format!("file {} already exists", path.display()));
        }
    }

    let mut opts = tokio::fs::OpenOptions::new();
    opts.create(true);
    if first {
        opts.write(true).truncate(true); // never glue onto an old file
    } else {
        opts.append(true);
    }

    let mut file = opts
        .open(path)
        .await
        .map_err(|e| format!("failed to open {}: {e:?}", path.display()))?;
    file.write_all(data)
        .await
        .map_err(|e| format!("failed to write {}: {e:?}", path.display()))
}

// ════════════════════════ Helpers ════════════════════════

/// "Image/PNG; charset=x" -> "image/png"
fn normalize_mime(raw: &str) -> String {
    raw.split(';').next().unwrap_or("").trim().to_ascii_lowercase()
}

fn mime_matches(pattern: &str, ct: &str) -> bool {
    match pattern.strip_suffix("/*") {
        Some(prefix) => ct.split('/').next() == Some(prefix),
        None => pattern == ct,
    }
}

fn mime_to_ext(ct: &str) -> String {
    let known = match ct {
        "image/jpeg" => "jpg",
        "image/svg+xml" => "svg",
        "image/x-icon" | "image/vnd.microsoft.icon" => "ico",
        "video/quicktime" => "mov",
        "video/x-matroska" => "mkv",
        "video/x-msvideo" => "avi",
        "audio/mpeg" => "mp3",
        "audio/x-wav" | "audio/wave" => "wav",
        "application/vnd.rar" | "application/x-rar-compressed" => "rar",
        "application/x-zip-compressed" => "zip",
        "application/x-7z-compressed" => "7z",
        "application/gzip" => "gz",
        "application/x-tar" => "tar",
        "application/msword" => "doc",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => "docx",
        "application/vnd.ms-excel" => "xls",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "xlsx",
        "application/vnd.ms-powerpoint" => "ppt",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => "pptx",
        "application/vnd.oasis.opendocument.text" => "odt",
        "application/vnd.oasis.opendocument.spreadsheet" => "ods",
        "application/vnd.oasis.opendocument.presentation" => "odp",
        "text/plain" => "txt",
        _ => "",
    };
    if !known.is_empty() {
        return known.to_string();
    }
    let sub = ct.rsplit('/').next().unwrap_or("");
    if !sub.is_empty() && sub.len() <= 10 && sub.chars().all(|c| c.is_ascii_alphanumeric()) {
        sub.to_string()
    } else {
        "bin".to_string()
    }
}

/// Keep only the final component and remove dangerous characters.
fn sanitize_name(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or("");
    let clean: String = last
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect();
    let clean = clean.trim_start_matches('.').to_string();
    if clean.is_empty() { "file".to_string() } else { clean }
}

/// Drop `..`, root and prefix components so a sub dir can't escape the storage root.
fn sanitize_relative(p: &Path) -> PathBuf {
    p.components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s),
            _ => None,
        })
        .collect()
}