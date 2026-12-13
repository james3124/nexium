//! Filesystem-backed browser storage: profiles, cookies, local storage,
//! history and sessions.

pub mod filesystem;
pub mod profiles;

pub use filesystem::{FsStore, read_locked, write_atomic};
pub use profiles::{
    Bookmark, DownloadEntry, HistoryEntry, MAX_BOOKMARKS, MAX_DOWNLOADS, Profile,
    ProfilePreferences, origin_file,
};
