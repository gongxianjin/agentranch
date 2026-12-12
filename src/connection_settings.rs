//! Plaintext local connection preferences, separate from execution evidence.
use std::{fmt, io::Read, path::{Path, PathBuf}};
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};

pub const CURRENT_SCHEMA: u32 = 2;
const MAX_FILE_BYTES: usize = 1_048_576;
const MAX_SECRET_BYTES: usize = 16 * 1024;

/// Fixed collaboration role. Exactly one worker per role: the pipeline moves a
/// task from split → develop → test → review, so a role may not be duplicated.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerRole { Split, Develop, Test, Review }
impl WorkerRole {
    pub const ALL: [Self; 4] = [Self::Split, Self::Develop, Self::Test, Self::Review];
    /// Stable wire/field name; also the id prefix of a worker bound to this role.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Split => "split", Self::Develop => "develop", Self::Test => "test", Self::Review => "review",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Split => "拆分", Self::Develop => "开发", Self::Test => "测试", Self::Review => "审查",
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelSettings {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
}
impl fmt::Debug for ModelSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelSettings")
            .field("base_url", &self.base_url)
            .field("api_key", &"[REDACTED]")
            .field("model", &self.model)
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfiguredWorker {
    pub id: String,
    pub role: WorkerRole,
    pub host: String,
    pub username: String,
    pub password: String,
}
impl fmt::Debug for ConfiguredWorker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfiguredWorker")
            .field("id", &self.id)
            .field("role", &self.role)
            .field("host", &self.host)
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectionSettings {
    pub schema: u32,
    pub model: ModelSettings,
    pub workers: Vec<ConfiguredWorker>,
}
impl fmt::Debug for ConnectionSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectionSettings")
            .field("schema", &self.schema)
            .field("model", &self.model)
            .field("workers", &self.workers)
            .finish()
    }
}
impl ModelSettings {
    /// Field rules of the model section alone. The settings wizard validates
    /// one page at a time, so this must not depend on any worker.
    pub fn validate_shape(&self) -> bool {
        let base_url = self.base_url.trim();
        let authority = base_url.strip_prefix("https://").unwrap_or_default();
        !(authority.is_empty() || authority.len() > 2048
            || authority.contains(['/', '?', '#', '@'])
            || authority.chars().any(|c| c.is_control() || c.is_whitespace())
            || authority.split(':').next().is_none_or(str::is_empty)
            || self.api_key.is_empty() || self.api_key.len() > MAX_SECRET_BYTES
            || self.api_key.chars().any(char::is_control)
            || self.model.trim().is_empty() || self.model.len() > 128
            || self.model.chars().any(char::is_control))
    }
}

impl ConfiguredWorker {
    /// Field rules of one worker entry alone; uniqueness across workers stays
    /// in [`ConnectionSettings::validate`].
    pub fn validate_shape(&self) -> bool {
        let host = self.host.trim();
        !(self.id.is_empty() || self.id.len() > 128
            || !self.id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            || host.parse::<std::net::Ipv4Addr>().is_err()
            || self.username.trim().is_empty() || self.username.len() > 128
            || self.username.chars().any(|c| c.is_control() || c.is_whitespace())
            || self.password.is_empty() || self.password.len() > MAX_SECRET_BYTES
            || self.password.chars().any(char::is_control))
    }
}

impl ConnectionSettings {
    pub fn validate(&self) -> Result<(), ConnectionSettingsError> {
        if self.schema != CURRENT_SCHEMA || self.workers.is_empty() {
            return Err(ConnectionSettingsError::InvalidInput);
        }
        if !self.model.validate_shape() {
            return Err(ConnectionSettingsError::InvalidInput);
        }
        let mut ids = std::collections::HashSet::with_capacity(self.workers.len());
        let mut hosts = std::collections::HashSet::with_capacity(self.workers.len());
        let mut roles = std::collections::HashSet::new();
        for worker in &self.workers {
            if !worker.validate_shape()
                || !ids.insert(worker.id.clone())
                || !roles.insert(worker.role)
                || !hosts.insert(worker.host.trim().to_owned())
            {
                return Err(ConnectionSettingsError::InvalidInput);
            }
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ConnectionSettingsError { InvalidInput, InvalidFile, Io }
impl fmt::Display for ConnectionSettingsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidInput => "请检查模型配置与 Worker 列表；至少配置一台 Worker，且四个角色各一台。",
            Self::InvalidFile => "本机连接配置损坏或格式不支持；请重新填写并保存。",
            Self::Io => "无法读写本机连接配置；请检查目录权限。",
        })
    }
}
impl std::error::Error for ConnectionSettingsError {}

pub struct ConnectionSettingsStore { directory: PathBuf }
impl ConnectionSettingsStore {
    pub fn new(directory: &Path) -> Self { Self { directory: directory.into() } }
    /// The plaintext SQLite settings database, separate from the run store.
    pub fn path(&self) -> PathBuf { self.directory.join("connection-settings.sqlite") }
    pub(crate) fn legacy_path(&self) -> PathBuf { self.directory.join("connection-settings.json") }

    pub fn load(&self) -> Result<Option<ConnectionSettings>, ConnectionSettingsError> {
        let path = self.path();
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() => {},
            Ok(_) => return Err(ConnectionSettingsError::Io),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return self.load_legacy(),
            Err(_) => return Err(ConnectionSettingsError::Io),
        }
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(database_error)?;
        let payload = db.query_row(
            "SELECT CASE WHEN length(CAST(payload AS BLOB)) <= ?1 THEN payload END
             FROM connection_settings WHERE id = 1",
            [MAX_FILE_BYTES as i64], |row| row.get::<_, Option<String>>(0),
        ).optional().map_err(database_error)?;
        let payload = payload.flatten().ok_or(ConnectionSettingsError::InvalidFile)?;
        decode_settings(payload.as_bytes()).map(Some)
    }

    fn load_legacy(&self) -> Result<Option<ConnectionSettings>, ConnectionSettingsError> {
        let file = match std::fs::File::open(self.legacy_path()) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(ConnectionSettingsError::Io),
        };
        let mut bytes = Vec::new();
        file.take((MAX_FILE_BYTES + 1) as u64).read_to_end(&mut bytes).map_err(|_| ConnectionSettingsError::Io)?;
        decode_settings(&bytes).map(Some)
    }

    pub fn save(&self, settings: &ConnectionSettings) -> Result<(), ConnectionSettingsError> {
        settings.validate()?;
        let payload = serde_json::to_string(settings).map_err(|_| ConnectionSettingsError::InvalidInput)?;
        if payload.len() > MAX_FILE_BYTES { return Err(ConnectionSettingsError::InvalidInput); }
        std::fs::create_dir_all(&self.directory).map_err(|_| ConnectionSettingsError::Io)?;
        let mut db = Connection::open(self.path()).map_err(database_error)?;
        let transaction = db.transaction().map_err(database_error)?;
        transaction.execute_batch(
            "CREATE TABLE IF NOT EXISTS connection_settings (
                id INTEGER PRIMARY KEY CHECK (id = 1), payload TEXT NOT NULL
            );",
        ).map_err(database_error)?;
        transaction.execute(
            "INSERT INTO connection_settings (id, payload) VALUES (1, ?1)
             ON CONFLICT (id) DO UPDATE SET payload = excluded.payload",
            [&payload],
        ).map_err(database_error)?;
        transaction.commit().map_err(database_error)
    }
}

fn decode_settings(bytes: &[u8]) -> Result<ConnectionSettings, ConnectionSettingsError> {
    if bytes.len() > MAX_FILE_BYTES { return Err(ConnectionSettingsError::InvalidFile); }
    let settings: ConnectionSettings = serde_json::from_slice(bytes).map_err(|_| ConnectionSettingsError::InvalidFile)?;
    settings.validate().map_err(|_| ConnectionSettingsError::InvalidFile)?;
    Ok(settings)
}

fn database_error(error: rusqlite::Error) -> ConnectionSettingsError {
    match error {
        rusqlite::Error::SqliteFailure(error, _) if matches!(error.code,
            ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt | ErrorCode::Unknown) => ConnectionSettingsError::InvalidFile,
        rusqlite::Error::InvalidColumnType(..) | rusqlite::Error::Utf8Error(..) => ConnectionSettingsError::InvalidFile,
        _ => ConnectionSettingsError::Io,
    }
}
