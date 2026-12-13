//! Browser profiles: isolated cookies, storage, history and sessions.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use url::Url;

use super::filesystem::FsStore;
use crate::networking::CookieRecord;
use crate::utils::{NxError, Result};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProfilePreferences {
    pub homepage: Option<String>,
    pub user_agent: Option<String>,
    pub permissions: HashMap<String, String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub url: String,
    pub title: Option<String>,
    pub timestamp_ms: u64,
}

/// Maximum number of bookmarks retained per profile (mirrors the 5000-entry
/// history cap). On overflow the oldest entries (front of the list) are
/// dropped; an updated entry keeps its original position, so it can still
/// be the oldest and dropped by a later overflow.
pub const MAX_BOOKMARKS: usize = 5_000;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Bookmark {
    pub url: String,
    pub title: Option<String>,
    pub tags: Vec<String>,
    pub created_ms: u64,
}

/// Maximum number of download entries retained per profile (mirrors the
/// [`MAX_BOOKMARKS`] cap). On overflow the oldest entries (front of the
/// list) are dropped and their files removed best-effort.
pub const MAX_DOWNLOADS: usize = 5_000;

/// One completed (or in-progress) download recorded in a profile's queue.
/// `state` is `"complete"` for a successful fetch; `path` is the
/// profile-relative location of the saved file (`downloads/<filename>`)
/// for profile browsers, or `None` for in-memory-only entries.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DownloadEntry {
    pub id: String,
    pub url: String,
    pub filename: String,
    pub bytes: u64,
    pub state: String,
    pub created_ms: u64,
    pub path: Option<String>,
}

/// Percent-decode `%XX` sequences (invalid sequences are kept literally);
/// `+` is literal (path/header encoding, not form encoding).
pub(crate) fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) = (
                char::from(bytes[index + 1]).to_digit(16),
                char::from(bytes[index + 2]).to_digit(16),
            )
        {
            out.push(((high << 4) | low) as u8);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Reduce `raw` to a safe single filename: the final path component
/// (split on `/` and `\`) with control characters replaced, surrounding
/// whitespace/quotes and leading dots stripped. Returns `None` when
/// nothing usable remains (empty, `.`/`..` only, separators only).
/// The result never contains a path separator, so joining it onto a
/// downloads directory cannot traverse outside that directory.
pub(crate) fn sanitize_download_filename(raw: &str) -> Option<String> {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .map(|character| {
            if character.is_control() {
                '_'
            } else {
                character
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('"').trim();
    let trimmed = trimmed.trim_start_matches('.').trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return None;
    }
    // Bound the length on a char boundary.
    let mut result = String::new();
    for character in trimmed.chars() {
        if result.len() + character.len_utf8() > 255 {
            break;
        }
        result.push(character);
    }
    let result = result.trim_end().trim_end_matches('.').to_owned();
    if result.is_empty() {
        None
    } else {
        Some(result)
    }
}

/// Derive a safe filename from the last non-empty path segment of `url`
/// (percent-decoded, then sanitized). `None` for unparseable URLs and
/// URLs whose path has no usable segment (e.g. `https://host/`).
pub(crate) fn download_filename_from_url(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    let segment = parsed
        .path_segments()?
        .filter(|segment| !segment.is_empty())
        .last()?;
    sanitize_download_filename(&percent_decode(segment))
}

/// Current wall-clock time in milliseconds since the Unix epoch (0 on error).
pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Upsert by URL: an existing entry keeps its position and its original
/// `created_ms`, with only `title`/`tags` replaced; a new entry is appended
/// with the current timestamp and the list is then trimmed to
/// [`MAX_BOOKMARKS`] by dropping the oldest entries from the front
/// (mirroring how history trims on append).
/// Returns the stored (or updated) bookmark.
pub(crate) fn upsert_bookmark(
    bookmarks: &mut Vec<Bookmark>,
    url: &str,
    title: Option<&str>,
    tags: &[String],
) -> Bookmark {
    if let Some(existing) = bookmarks.iter_mut().find(|bookmark| bookmark.url == url) {
        existing.title = title.map(str::to_owned);
        existing.tags = tags.to_vec();
        return existing.clone();
    }
    let bookmark = Bookmark {
        url: url.to_owned(),
        title: title.map(str::to_owned),
        tags: tags.to_vec(),
        created_ms: now_ms(),
    };
    bookmarks.push(bookmark.clone());
    if bookmarks.len() > MAX_BOOKMARKS {
        let excess = bookmarks.len() - MAX_BOOKMARKS;
        bookmarks.drain(0..excess);
    }
    bookmark
}

pub struct Profile {
    name: String,
    store: FsStore,
}

impl Profile {
    pub fn open(data_dir: &Path, name: &str) -> Result<Self> {
        validate_profile_name(name)?;
        let root = data_dir.join("profiles").join(name);
        let store = FsStore::new(root)?;
        for directory in [
            "cookies",
            "storage/local",
            "storage/session",
            "cache",
            "sessions",
            "downloads",
            "history",
            "bookmarks",
        ] {
            store.ensure_dir(directory)?;
        }
        Ok(Self {
            name: name.to_owned(),
            store,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn root(&self) -> &Path {
        self.store.root()
    }

    pub fn preferences(&self) -> Result<ProfilePreferences> {
        Ok(self
            .store
            .read_json::<ProfilePreferences>("preferences.json")?
            .unwrap_or_default())
    }

    pub fn save_preferences(&self, preferences: &ProfilePreferences) -> Result<()> {
        self.store.write_json("preferences.json", preferences)
    }

    pub fn load_cookies(&self) -> Result<Vec<CookieRecord>> {
        Ok(self
            .store
            .read_json::<Vec<CookieRecord>>("cookies/cookies.json")?
            .unwrap_or_default())
    }

    pub fn save_cookies(&self, cookies: &[CookieRecord]) -> Result<()> {
        let records = cookies.to_vec();
        self.store.write_json("cookies/cookies.json", &records)
    }

    pub fn load_local_storage(&self, origin: &str) -> Result<HashMap<String, String>> {
        let path = format!("storage/local/{}", origin_file(origin));
        Ok(self
            .store
            .read_json::<HashMap<String, String>>(&path)?
            .unwrap_or_default())
    }

    pub fn save_local_storage(
        &self,
        origin: &str,
        storage: &HashMap<String, String>,
    ) -> Result<()> {
        let path = format!("storage/local/{}", origin_file(origin));
        if storage.is_empty() {
            self.store.remove_file(&path)
        } else {
            self.store.write_json(&path, storage)
        }
    }

    pub fn history(&self) -> Result<Vec<HistoryEntry>> {
        Ok(self
            .store
            .read_json::<Vec<HistoryEntry>>("history/history.json")?
            .unwrap_or_default())
    }

    pub fn append_history(&self, url: &str, title: Option<&str>) -> Result<()> {
        let mut history = self.history()?;
        let timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis() as u64)
            .unwrap_or(0);
        history.push(HistoryEntry {
            url: url.to_owned(),
            title: title.map(str::to_owned),
            timestamp_ms,
        });
        if history.len() > 5_000 {
            let excess = history.len() - 5_000;
            history.drain(0..excess);
        }
        self.store.write_json("history/history.json", &history)
    }

    /// Load bookmarks from `bookmarks/bookmarks.json`. A missing or corrupt
    /// file yields an empty list; this never panics or fails.
    pub fn bookmarks(&self) -> Vec<Bookmark> {
        self.store
            .read_json::<Vec<Bookmark>>("bookmarks/bookmarks.json")
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    /// Add a bookmark, or update the existing entry for `url` in place
    /// (title/tags replaced, original `created_ms` and position kept).
    /// New entries are appended with the current time; the list is capped
    /// at [`MAX_BOOKMARKS`] with the oldest entries dropped on overflow.
    /// A corrupt existing file is treated as empty and overwritten.
    /// Returns the stored (or updated) bookmark.
    pub fn add_bookmark(
        &self,
        url: &str,
        title: Option<&str>,
        tags: &[String],
    ) -> Result<Bookmark> {
        let mut bookmarks = self.bookmarks();
        let bookmark = upsert_bookmark(&mut bookmarks, url, title, tags);
        self.store
            .write_json("bookmarks/bookmarks.json", &bookmarks)?;
        Ok(bookmark)
    }

    /// Remove the bookmark for `url`, persisting the removal. Returns
    /// `true` only when an entry was present and the updated list was
    /// written; a missing URL (or a failed write) returns `false`.
    pub fn remove_bookmark(&self, url: &str) -> bool {
        let mut bookmarks = self.bookmarks();
        let original_len = bookmarks.len();
        bookmarks.retain(|bookmark| bookmark.url != url);
        if bookmarks.len() == original_len {
            return false;
        }
        self.store
            .write_json("bookmarks/bookmarks.json", &bookmarks)
            .is_ok()
    }

    /// Load download entries from `downloads/downloads.json`. A missing
    /// or corrupt file yields an empty list; this never panics or fails.
    pub fn downloads(&self) -> Vec<DownloadEntry> {
        self.store
            .read_json::<Vec<DownloadEntry>>("downloads/downloads.json")
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    /// Append `entry` to the persisted queue and write it back. The list
    /// is capped at [`MAX_DOWNLOADS`] with the oldest entries dropped on
    /// overflow (their files are removed best-effort). A corrupt existing
    /// file is treated as empty and overwritten. Returns the stored entry.
    pub fn add_download(&self, entry: DownloadEntry) -> Result<DownloadEntry> {
        let mut downloads = self.downloads();
        downloads.push(entry.clone());
        if downloads.len() > MAX_DOWNLOADS {
            let excess = downloads.len() - MAX_DOWNLOADS;
            let dropped: Vec<DownloadEntry> = downloads.drain(0..excess).collect();
            for dropped_entry in &dropped {
                self.remove_downloads_file(dropped_entry);
            }
        }
        self.store
            .write_json("downloads/downloads.json", &downloads)?;
        Ok(entry)
    }

    /// Remove the entry with `id` from the persisted queue, persisting
    /// the removal and deleting its file best-effort. Returns `true`
    /// only when an entry was present and the updated list was written;
    /// a missing ID (or a failed write) returns `false`.
    pub fn remove_download(&self, id: &str) -> bool {
        let mut downloads = self.downloads();
        let removed: Vec<DownloadEntry> = downloads
            .iter()
            .filter(|entry| entry.id == id)
            .cloned()
            .collect();
        if removed.is_empty() {
            return false;
        }
        downloads.retain(|entry| entry.id != id);
        if self
            .store
            .write_json("downloads/downloads.json", &downloads)
            .is_err()
        {
            return false;
        }
        for entry in &removed {
            self.remove_downloads_file(entry);
        }
        true
    }

    /// Clear the persisted queue (writing an empty list) and delete all
    /// recorded files best-effort.
    pub fn clear_downloads(&self) -> Result<()> {
        let downloads = self.downloads();
        self.store
            .write_json("downloads/downloads.json", &Vec::<DownloadEntry>::new())?;
        for entry in &downloads {
            self.remove_downloads_file(entry);
        }
        Ok(())
    }

    /// Best-effort deletion of `entry`'s file. Only ever touches files
    /// recorded under `downloads/` (our own writes); anything else in
    /// the persisted `path` is ignored.
    fn remove_downloads_file(&self, entry: &DownloadEntry) {
        if let Some(path) = &entry.path
            && path.starts_with("downloads/")
            && !path.contains("..")
        {
            let _ = self.store.remove_file(path);
        }
    }

    pub fn session_path(&self) -> PathBuf {
        self.store.root().join("sessions/current.json")
    }

    pub fn cache_dir(&self) -> PathBuf {
        self.store.root().join("cache")
    }

    pub fn indexeddb_dir(&self, origin: &str) -> Result<PathBuf> {
        let key = origin_file(origin);
        let key = key.trim_end_matches(".json");
        let relative = format!("storage/indexeddb/{key}");
        self.store.ensure_dir(&relative)
    }

    pub fn downloads_dir(&self) -> PathBuf {
        self.store.root().join("downloads")
    }
}

pub fn origin_file(origin: &str) -> String {
    let sanitized: String = origin
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
                character
            } else {
                '_'
            }
        })
        .take(80)
        .collect();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    origin.hash(&mut hasher);
    format!("{sanitized}-{:016x}.json", hasher.finish())
}

fn validate_profile_name(name: &str) -> Result<()> {
    if name.is_empty()
        || !name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
    {
        return Err(NxError::Storage(format!("invalid profile name: {name:?}")));
    }
    Ok(())
}
