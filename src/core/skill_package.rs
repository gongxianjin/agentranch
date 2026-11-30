//! Skill ZIP bundle validation (T7 phase 1).
//!
//! A skill bundle is untrusted desktop input. It is parsed in memory, fully
//! validated, and only then stored; nothing here writes to disk or executes
//! anything. The container reader is deliberately small (store + deflate,
//! single disk, no zip64, no encryption) so its bounds are auditable; every
//! rejection carries one stable code.
//!
//! Format source: skill-hub — a skill is one directory holding `SKILL.md`
//! (frontmatter `name`/`description`) plus optional `scripts/`, `assets/`,
//! `EVIDENCE.md`.
use std::fmt;
use std::io::Read;

pub const MAX_ENTRIES: usize = 256;
pub const MAX_TOTAL_BYTES: u64 = 8 * 1024 * 1024;
pub const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
pub const MAX_DESCRIPTION_BYTES: usize = 1024;

/// Extensions a bundle may carry. Scripts are included because the skill
/// contract allows `scripts/`; executables and archives are not, so a bundle
/// can never smuggle a binary past review.
const ALLOWED_EXTENSIONS: [&str; 19] = [
    "md", "txt", "json", "yaml", "yml", "toml", "csv", "ini", "cfg", "sh", "bash", "py", "js",
    "ts", "html", "css", "svg", "png", "jpg",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SkillClass {
    /// Nothing in the bundle matched a secret marker.
    Public,
    /// At least one marker matched: the skill must stay on this machine.
    Private,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillFile {
    /// Path relative to the skill root, forward slashes only.
    pub path: String,
    pub bytes: Vec<u8>,
    pub executable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillBundle {
    pub name: String,
    pub description: String,
    pub class: SkillClass,
    pub files: Vec<SkillFile>,
}

#[derive(Debug)]
pub struct SkillError {
    pub code: &'static str,
    pub detail: String,
}

impl fmt::Display for SkillError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code, self.detail)
    }
}

impl std::error::Error for SkillError {}

fn reject<T>(code: &'static str, detail: impl Into<String>) -> Result<T, SkillError> {
    Err(SkillError { code, detail: detail.into() })
}

pub fn parse_zip(raw: &[u8]) -> Result<SkillBundle, SkillError> {
    let directory = central_directory(raw)?;
    if directory.len() > MAX_ENTRIES {
        return reject("entry_count", format!("{} entries exceed the {MAX_ENTRIES} bound", directory.len()));
    }
    // Pass 1: every structural rule and every declared size is checked before
    // a single entry is inflated, so a bomb cannot allocate its way past the
    // bounds.
    let mut root: Option<String> = None;
    let mut seen = std::collections::BTreeSet::new();
    let mut declared_total = 0_u64;
    let mut planned: Vec<(String, &DirectoryEntry)> = Vec::new();
    for entry in &directory {
        if entry.uncompressed > MAX_FILE_BYTES {
            return reject("file_too_large", format!("{} declares {} bytes", entry.name, entry.uncompressed));
        }
        declared_total = declared_total.saturating_add(entry.uncompressed);
        if declared_total > MAX_TOTAL_BYTES {
            return reject("total_too_large", "bundle declares more than 8 MiB");
        }
        if entry.is_directory() {
            continue;
        }
        if !seen.insert(entry.name.clone()) {
            return reject("duplicate_path", format!("{} appears twice", entry.name));
        }
        let (entry_root, relative) = match entry.name.split_once('/') {
            Some((root, relative)) if !root.is_empty() && !relative.is_empty() => (root.to_owned(), relative.to_owned()),
            _ => return reject("mixed_roots", format!("{} is not inside a skill directory", entry.name)),
        };
        match &root {
            Some(existing) if existing != &entry_root => {
                return reject("mixed_roots", format!("{} and {entry_root} are different skill roots", entry.name))
            }
            Some(_) => {}
            None => root = Some(entry_root),
        }
        check_file_path(&relative)?;
        planned.push((relative, entry));
    }
    // Pass 2: inflate and verify (CRC, declared size).
    let mut files = Vec::with_capacity(planned.len());
    for (path, entry) in planned {
        files.push(SkillFile { path, bytes: entry.extract(raw)?, executable: entry.executable() });
    }
    let Some(name) = root else {
        return reject("missing_skill_md", "bundle has no skill directory");
    };
    check_name(&name)?;
    let skill_md = files
        .iter()
        .find(|file| file.path == "SKILL.md")
        .ok_or_else(|| SkillError { code: "missing_skill_md", detail: format!("{name}/SKILL.md is missing") })?;
    let text = std::str::from_utf8(&skill_md.bytes)
        .map_err(|_| SkillError { code: "missing_frontmatter", detail: "SKILL.md is not UTF-8".into() })?;
    let (declared_name, description) = frontmatter(text)?;
    if declared_name != name {
        return reject("bad_name", format!("frontmatter name {declared_name} differs from directory {name}"));
    }
    check_name(&declared_name)?;
    if description.is_empty() || description.len() > MAX_DESCRIPTION_BYTES {
        return reject("bad_description", format!("description is {} bytes", description.len()));
    }
    files.sort_by(|left, right| left.path.cmp(&right.path));
    let class = if files.iter().any(|file| contains_secret(&file.bytes)) { SkillClass::Private } else { SkillClass::Public };
    Ok(SkillBundle { name, description, class, files })
}

// ---- ZIP container ------------------------------------------------------

struct DirectoryEntry {
    name: String,
    method: u16,
    crc: u32,
    compressed: u64,
    uncompressed: u64,
    mode: u32,
    local_offset: u64,
}

impl DirectoryEntry {
    fn is_directory(&self) -> bool {
        self.name.ends_with('/')
    }
    fn executable(&self) -> bool {
        self.mode & 0o111 != 0
    }
    /// Read and verify one entry. The local header, not the central record,
    /// decides where the data starts; both must agree on the name.
    fn extract(&self, raw: &[u8]) -> Result<Vec<u8>, SkillError> {
        let start = self.local_offset as usize;
        let header = raw.get(start..start + 30).ok_or_else(local_bad)?;
        if u32::from_le_bytes(header[0..4].try_into().unwrap()) != 0x0403_4b50 {
            return reject("bad_zip", format!("{} local header signature missing", self.name));
        }
        let name_len = u16::from_le_bytes(header[26..28].try_into().unwrap()) as usize;
        let extra_len = u16::from_le_bytes(header[28..30].try_into().unwrap()) as usize;
        let name_start = start + 30;
        let name = raw.get(name_start..name_start + name_len).ok_or_else(local_bad)?;
        if name != self.name.as_bytes() {
            return reject("bad_zip", format!("{} local name differs from the central directory", self.name));
        }
        let data_start = name_start + name_len + extra_len;
        let data_end = data_start.checked_add(self.compressed as usize).ok_or_else(local_bad)?;
        let data = raw.get(data_start..data_end).ok_or_else(local_bad)?;
        let bytes = match self.method {
            0 => {
                if self.compressed != self.uncompressed {
                    return reject("size_mismatch", format!("{} stored sizes differ", self.name));
                }
                data.to_vec()
            }
            8 => {
                let mut out = Vec::new();
                flate2::read::DeflateDecoder::new(data)
                    .take(self.uncompressed + 1)
                    .read_to_end(&mut out)
                    .map_err(|error| SkillError { code: "bad_zip", detail: format!("{} inflate failed: {error}", self.name) })?;
                out
            }
            _ => return reject("unsupported_compression", format!("{} uses method {}", self.name, self.method)),
        };
        if bytes.len() as u64 != self.uncompressed {
            return reject("size_mismatch", format!("{} inflated to {} bytes, declared {}", self.name, bytes.len(), self.uncompressed));
        }
        if crc32(&bytes) != self.crc {
            return reject("crc_mismatch", format!("{} fails its CRC", self.name));
        }
        Ok(bytes)
    }
}

fn local_bad() -> SkillError {
    SkillError { code: "bad_zip", detail: "local header out of bounds".into() }
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = flate2::Crc::new();
    crc.update(bytes);
    crc.sum()
}

/// Walk the end-of-central-directory record and every central directory
/// entry. Names are validated here so a hostile name never survives to the
/// extraction step.
fn central_directory(raw: &[u8]) -> Result<Vec<DirectoryEntry>, SkillError> {
    if raw.len() < 22 {
        return reject("bad_zip", "file is smaller than an end-of-central-directory record");
    }
    let lowest = raw.len().saturating_sub(22 + 65535);
    let mut eocd = None;
    for position in (lowest..=raw.len() - 22).rev() {
        if raw[position..position + 4] == [0x50, 0x4b, 0x05, 0x06] {
            let comment = u16::from_le_bytes(raw[position + 20..position + 22].try_into().unwrap()) as usize;
            if position + 22 + comment == raw.len() {
                eocd = Some(position);
                break;
            }
        }
    }
    let Some(eocd) = eocd else { return reject("bad_zip", "end-of-central-directory record missing") };
    let record = &raw[eocd..eocd + 22];
    let disk = u16::from_le_bytes(record[4..6].try_into().unwrap());
    let directory_disk = u16::from_le_bytes(record[6..8].try_into().unwrap());
    let entries_here = u16::from_le_bytes(record[8..10].try_into().unwrap());
    let entries = u16::from_le_bytes(record[10..12].try_into().unwrap());
    let size = u32::from_le_bytes(record[12..16].try_into().unwrap());
    let offset = u32::from_le_bytes(record[16..20].try_into().unwrap());
    if disk != 0 || directory_disk != 0 || entries_here != entries {
        return reject("bad_zip", "multi-disk archives are not supported");
    }
    if size == u32::MAX || offset == u32::MAX {
        return reject("bad_zip", "zip64 archives are not supported");
    }
    let start = offset as usize;
    let end = start.checked_add(size as usize).ok_or_else(|| SkillError { code: "bad_zip", detail: "central directory bounds overflow".into() })?;
    if end != eocd {
        return reject("bad_zip", "central directory does not end at the EOCD record");
    }
    let mut remaining = &raw[start..end];
    let mut out = Vec::new();
    for _ in 0..entries {
        let header = remaining.get(..46).ok_or_else(|| SkillError { code: "bad_zip", detail: "central entry truncated".into() })?;
        if u32::from_le_bytes(header[0..4].try_into().unwrap()) != 0x0201_4b50 {
            return reject("bad_zip", "central entry signature missing");
        }
        let flags = u16::from_le_bytes(header[8..10].try_into().unwrap());
        let method = u16::from_le_bytes(header[10..12].try_into().unwrap());
        let crc = u32::from_le_bytes(header[16..20].try_into().unwrap());
        let compressed = u32::from_le_bytes(header[20..24].try_into().unwrap());
        let uncompressed = u32::from_le_bytes(header[24..28].try_into().unwrap());
        let name_len = u16::from_le_bytes(header[28..30].try_into().unwrap()) as usize;
        let extra_len = u16::from_le_bytes(header[30..32].try_into().unwrap()) as usize;
        let comment_len = u16::from_le_bytes(header[32..34].try_into().unwrap()) as usize;
        let disk_start = u16::from_le_bytes(header[34..36].try_into().unwrap());
        let mode = u32::from_le_bytes(header[38..42].try_into().unwrap()) >> 16;
        let local_offset = u32::from_le_bytes(header[42..46].try_into().unwrap());
        let stride = 46 + name_len + extra_len + comment_len;
        let record = remaining.get(..stride).ok_or_else(|| SkillError { code: "bad_zip", detail: "central entry truncated".into() })?;
        remaining = &remaining[stride..];
        let name = std::str::from_utf8(&record[46..46 + name_len])
            .map_err(|_| SkillError { code: "not_utf8", detail: "entry name is not UTF-8".into() })?
            .to_owned();
        if flags & 0x0001 != 0 {
            return reject("encrypted", format!("{name} is encrypted"));
        }
        if compressed == u32::MAX || uncompressed == u32::MAX || local_offset == u32::MAX {
            return reject("bad_zip", "zip64 entries are not supported");
        }
        if disk_start != 0 {
            return reject("bad_zip", "multi-disk archives are not supported");
        }
        if !matches!(method, 0 | 8) {
            return reject("unsupported_compression", format!("{name} uses method {method}"));
        }
        check_container_path(&name)?;
        check_entry_type(&name, mode)?;
        out.push(DirectoryEntry {
            name,
            method,
            crc,
            compressed: compressed as u64,
            uncompressed: uncompressed as u64,
            mode,
            local_offset: local_offset as u64,
        });
    }
    Ok(out)
}

// ---- path and type rules ------------------------------------------------

fn check_container_path(name: &str) -> Result<(), SkillError> {
    if name.is_empty() || name.contains('\u{0}') || name.contains('\\') || name.starts_with('/') {
        return reject("unsafe_path", format!("{name:?} is not a portable relative path"));
    }
    let trimmed = name.strip_suffix('/').unwrap_or(name);
    if trimmed.is_empty() {
        return reject("unsafe_path", format!("{name:?} has an empty root"));
    }
    for segment in trimmed.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return reject("unsafe_path", format!("{name:?} has an empty, dot or parent segment"));
        }
        if !segment.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')) {
            return reject("unsafe_path", format!("{name:?} has a segment outside [A-Za-z0-9._-]"));
        }
    }
    // A Windows drive or a stream separator must never appear even without
    // a leading slash (the reader runs on Windows).
    if name.contains(':') {
        return reject("unsafe_path", format!("{name:?} contains a drive or stream separator"));
    }
    Ok(())
}

fn check_entry_type(name: &str, mode: u32) -> Result<(), SkillError> {
    match mode & 0o170_000 {
        0 | 0o100_000 => Ok(()),
        0o120_000 => reject("symlink", format!("{name} is a symbolic link")),
        _ => reject("device", format!("{name} is not a regular file")),
    }
}

/// Path rules for files inside the skill root (the root itself is already
/// validated). Extension whitelist applies here, so it also covers nested
/// directories.
fn check_file_path(relative: &str) -> Result<(), SkillError> {
    let extension = std::path::Path::new(relative)
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase);
    match extension {
        Some(extension) if ALLOWED_EXTENSIONS.contains(&extension.as_str()) => Ok(()),
        _ => reject("bad_extension", format!("{relative} has an extension outside the whitelist")),
    }
}

// ---- frontmatter --------------------------------------------------------

/// `---` / `key: value` lines / `---`. Values are single-line; surrounding
/// quotes are stripped. Anything else fails closed — a skill description is
/// prompt input and must be unambiguous.
fn frontmatter(text: &str) -> Result<(String, String), SkillError> {
    let mut lines = text.lines().map(|line| line.trim_end_matches('\r'));
    if lines.next() != Some("---") {
        return reject("missing_frontmatter", "SKILL.md must start with a --- frontmatter block");
    }
    let mut name = None;
    let mut description = None;
    let mut closed = false;
    for line in lines {
        if line == "---" {
            closed = true;
            break;
        }
        if line.trim().is_empty() {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            return reject("missing_frontmatter", format!("frontmatter line {line:?} is not key: value"));
        };
        let value = value.trim();
        let value = value.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')).unwrap_or(value).to_owned();
        match key.trim() {
            "name" => name = Some(value),
            "description" => description = Some(value),
            _ => {}
        }
    }
    if !closed {
        return reject("missing_frontmatter", "frontmatter block is not closed");
    }
    match (name, description) {
        (Some(name), Some(description)) => Ok((name, description)),
        _ => reject("missing_frontmatter", "frontmatter must carry name and description"),
    }
}

fn check_name(name: &str) -> Result<(), SkillError> {
    let bytes = name.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= 64
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes.iter().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
        && !name.ends_with('-');
    if valid {
        Ok(())
    } else {
        reject("bad_name", format!("{name:?} must match ^[a-z0-9][a-z0-9-]{{0,63}}$"))
    }
}

// ---- secret classification ---------------------------------------------

const SECRET_MARKERS: [&str; 9] = [
    "PRIVATE KEY-----",
    "BEGIN OPENSSH PRIVATE KEY",
    "ghp_",
    "github_pat_",
    "xoxb-",
    "xoxp-",
    "AKIA",
    "~/.ssh",
    ".ssh/id_",
];

/// Private when any file carries a credential shape or a private address.
/// This is a classification, not a redaction: the bundle is still valid, it
/// just may not be shipped to a worker without per-project confirmation.
fn contains_secret(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes);
    if SECRET_MARKERS.iter().any(|marker| text.contains(marker)) {
        return true;
    }
    contains_private_ip(&text)
}

fn contains_private_ip(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if !bytes[index].is_ascii_digit() {
            index += 1;
            continue;
        }
        let mut quad = [0_u16; 4];
        let mut part = 0;
        let mut cursor = index;
        loop {
            let start = cursor;
            while cursor < bytes.len() && bytes[cursor].is_ascii_digit() && cursor - start < 3 {
                cursor += 1;
            }
            if cursor == start {
                break;
            }
            quad[part] = text[start..cursor].parse().unwrap_or(u16::MAX);
            if part == 3 {
                break;
            }
            if cursor < bytes.len() && bytes[cursor] == b'.' {
                part += 1;
                cursor += 1;
            } else {
                break;
            }
        }
        let boundary_after = cursor >= bytes.len() || !bytes[cursor].is_ascii_digit();
        if part == 3 && boundary_after && quad.iter().all(|value| *value <= 255) {
            let [a, b, ..] = quad;
            let private = a == 10 || (a == 192 && b == 168) || (a == 172 && (16..=31).contains(&b));
            if private {
                return true;
            }
        }
        index = cursor.max(index + 1);
    }
    false
}
