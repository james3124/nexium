//! Browser management: profiles, contexts, tabs, navigation history and
//! session persistence.

pub mod page;

pub use page::Page;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::config::Config;
use crate::engine::css::Viewport;
use crate::engine::javascript::{
    ScriptOptions, run_page_scripts_inline_persistent, run_page_scripts_persistent,
};
use crate::interaction::{
    AccessibilityNode, DomSnapshot, ElementInfo, ExtractedPage, InputResult, MouseButton,
    Navigation, PageSession, PageSessionState, PendingDownload, extract_page,
};
use crate::networking::{HttpClient, Request, parse_url};
use crate::rendering::{RenderOptions, RenderedPage, render_page};
use crate::storage::profiles::{
    download_filename_from_url, now_ms, percent_decode, sanitize_download_filename, upsert_bookmark,
};
use crate::storage::{Bookmark, DownloadEntry, HistoryEntry, Profile, read_locked, write_atomic};
use crate::utils::{NxError, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TabId(pub u64);

#[derive(Clone, Debug)]
pub struct Tab {
    pub id: TabId,
    pub page: Option<Page>,
    pub history: Vec<Url>,
    pub history_index: usize,
    pub session_storage: HashMap<String, String>,
    pub title: Option<String>,
    pub scroll_x: f32,
    pub scroll_y: f32,
    /// Interaction state (hover/focus/selection/pending navigation)
    /// captured from the last `PageSession` for this tab and restored
    /// into the next one. In-memory only; not part of the on-disk
    /// `SessionTab` format.
    pub interaction_state: Option<PageSessionState>,
}

impl Tab {
    fn empty(id: TabId) -> Self {
        Self {
            id,
            page: None,
            history: Vec::new(),
            history_index: 0,
            session_storage: HashMap::new(),
            title: None,
            scroll_x: 0.0,
            scroll_y: 0.0,
            interaction_state: None,
        }
    }

    pub fn url(&self) -> Option<&Url> {
        self.page
            .as_ref()
            .map(|page| &page.url)
            .or_else(|| self.history.get(self.history_index))
    }

    pub fn can_go_back(&self) -> bool {
        self.history_index > 0
    }

    pub fn can_go_forward(&self) -> bool {
        self.history_index + 1 < self.history.len()
    }
}

#[derive(Serialize, Deserialize)]
struct SessionData {
    active: usize,
    tabs: Vec<SessionTab>,
}

#[derive(Serialize, Deserialize)]
struct SessionTab {
    url: String,
    history: Vec<String>,
    history_index: usize,
    session_storage: HashMap<String, String>,
    #[serde(default)]
    scroll_x: f32,
    #[serde(default)]
    scroll_y: f32,
}

pub struct Browser {
    config: Config,
    client: Arc<HttpClient>,
    profile: Option<Profile>,
    tabs: Vec<Tab>,
    active: usize,
    next_tab_id: u64,
    /// Bookmarks for a non-profile browser (in-memory only, lost on drop).
    /// Profile-backed browsers persist instead and leave this empty.
    memory_bookmarks: Vec<Bookmark>,
    /// Download queue for a non-profile browser (metadata only; the bytes
    /// are kept alongside in `memory_download_bytes`, lost on drop).
    memory_downloads: Vec<DownloadEntry>,
    /// Downloaded bytes for a non-profile browser, keyed by entry ID.
    memory_download_bytes: HashMap<String, Vec<u8>>,
    /// `<a download>` activation recorded by the most recent click,
    /// awaiting conversion into a download when its navigation is
    /// followed via [`Self::navigate_navigation`].
    pending_download: Option<PendingDownload>,
}

impl Browser {
    pub fn new(config: Config) -> Self {
        let client = Arc::new(HttpClient::new(&config));
        Self {
            config,
            client,
            profile: None,
            tabs: Vec::new(),
            active: 0,
            next_tab_id: 1,
            memory_bookmarks: Vec::new(),
            memory_downloads: Vec::new(),
            memory_download_bytes: HashMap::new(),
            pending_download: None,
        }
    }

    /// Open a browser context using a persistent profile under `data_dir`.
    pub fn with_profile(config: Config, name: &str) -> Result<Self> {
        let profile = Profile::open(&config.data_dir, name)?;
        let preferences = profile.preferences()?;
        let mut config = config;
        if let Some(user_agent) = preferences.user_agent {
            config.user_agent = user_agent;
        }
        let client = Arc::new(HttpClient::new(&config));
        if let Ok(records) = profile.load_cookies() {
            client.restore_cookies(&records);
        }
        let _ = client.set_cache_dir(&profile.cache_dir());
        Ok(Self {
            config,
            client,
            profile: Some(profile),
            tabs: Vec::new(),
            active: 0,
            next_tab_id: 1,
            memory_bookmarks: Vec::new(),
            memory_downloads: Vec::new(),
            memory_download_bytes: HashMap::new(),
            pending_download: None,
        })
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn client(&self) -> &HttpClient {
        &self.client
    }

    pub fn profile(&self) -> Option<&Profile> {
        self.profile.as_ref()
    }

    pub fn tabs(&self) -> &[Tab] {
        &self.tabs
    }

    pub fn active_tab(&self) -> Option<&Tab> {
        self.tabs.get(self.active)
    }

    pub fn active_page(&self) -> Option<&Page> {
        self.active_tab().and_then(|tab| tab.page.as_ref())
    }

    pub fn tab(&self, id: TabId) -> Option<&Tab> {
        self.tabs.iter().find(|tab| tab.id == id)
    }

    pub fn history(&self) -> Vec<HistoryEntry> {
        self.profile
            .as_ref()
            .and_then(|profile| profile.history().ok())
            .unwrap_or_default()
    }

    /// All bookmarks: persisted ones for a profile browser, or the
    /// in-memory list for a non-profile browser. A missing/corrupt
    /// profile file yields an empty list (never panics).
    pub fn bookmarks(&self) -> Vec<Bookmark> {
        match &self.profile {
            Some(profile) => profile.bookmarks(),
            None => self.memory_bookmarks.clone(),
        }
    }

    /// Add a bookmark, or update the existing entry for `url` in place
    /// (title/tags replaced; original `created_ms` and position kept).
    /// Persists to the profile when one is active; otherwise keeps the
    /// entry in memory only. Returns the stored (or updated) bookmark.
    pub fn add_bookmark(
        &mut self,
        url: &str,
        title: Option<&str>,
        tags: &[String],
    ) -> Result<Bookmark> {
        match &self.profile {
            Some(profile) => profile.add_bookmark(url, title, tags),
            None => Ok(upsert_bookmark(
                &mut self.memory_bookmarks,
                url,
                title,
                tags,
            )),
        }
    }

    /// Remove the bookmark for `url`. Returns `true` when an entry was
    /// removed (and, for a profile browser, successfully persisted).
    pub fn remove_bookmark(&mut self, url: &str) -> bool {
        match &self.profile {
            Some(profile) => profile.remove_bookmark(url),
            None => {
                let original_len = self.memory_bookmarks.len();
                self.memory_bookmarks.retain(|bookmark| bookmark.url != url);
                self.memory_bookmarks.len() != original_len
            }
        }
    }

    /// All download entries: the persisted queue for a profile browser,
    /// or the in-memory list for a non-profile browser. A missing/corrupt
    /// profile file yields an empty list (never panics).
    pub fn downloads(&self) -> Vec<DownloadEntry> {
        match &self.profile {
            Some(profile) => profile.downloads(),
            None => self.memory_downloads.clone(),
        }
    }

    /// Download `url` through the browser's HTTP client and record it in
    /// the queue. Requires a 2xx response (an error is returned and no
    /// entry recorded otherwise).
    ///
    /// Filename resolution: an explicit `filename` wins, then the
    /// response's `Content-Disposition` filename, then the final URL's
    /// last path segment, then `"download"`. Every candidate is sanitized
    /// to a single safe path component (no traversal, no absolute paths).
    ///
    /// Profile browsers write the bytes under the profile's `downloads/`
    /// directory (suffixed `-1`, `-2`, ... on collisions) and persist the
    /// entry; non-profile browsers keep metadata plus bytes in memory
    /// (see [`Self::download_bytes`]). The returned entry has
    /// `state == "complete"`.
    pub async fn download_url(
        &mut self,
        url: &str,
        filename: Option<&str>,
    ) -> Result<DownloadEntry> {
        static DOWNLOAD_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let parsed = parse_url(url)?;
        let response = self.client.fetch(Request::get(parsed)).await?;
        if !response.status.is_success() {
            return Err(NxError::Browser(format!(
                "download failed: HTTP {} for {}",
                response.status, response.url
            )));
        }
        let final_url = response.url.to_string();
        let resolved = filename
            .map(str::trim)
            .filter(|candidate| !candidate.is_empty())
            .and_then(sanitize_download_filename)
            .or_else(|| {
                response
                    .header("content-disposition")
                    .and_then(content_disposition_filename)
                    .and_then(|name| sanitize_download_filename(&name))
            })
            .or_else(|| download_filename_from_url(&final_url))
            .unwrap_or_else(|| "download".to_owned());
        let created_ms = now_ms();
        let sequence = DOWNLOAD_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let entry = DownloadEntry {
            id: format!("dl-{created_ms}-{sequence}"),
            url: final_url,
            filename: resolved,
            bytes: response.body.len() as u64,
            state: "complete".to_owned(),
            created_ms,
            path: None,
        };
        match &self.profile {
            Some(profile) => {
                let dir = profile.downloads_dir();
                let mut filename = entry.filename.clone();
                let mut suffix = 1u32;
                // `downloads.json` is the queue file itself; never hand
                // that name (or an existing file) to a download.
                while filename == "downloads.json" || dir.join(&filename).exists() {
                    filename = suffixed_filename(&entry.filename, suffix);
                    suffix += 1;
                }
                let mut stored = entry.clone();
                stored.filename = filename.clone();
                stored.path = Some(format!("downloads/{filename}"));
                write_atomic(&dir.join(&filename), &response.body)?;
                profile.add_download(stored)
            }
            None => {
                let id = entry.id.clone();
                self.memory_download_bytes
                    .insert(id, response.body.to_vec());
                self.memory_downloads.push(entry.clone());
                if self.memory_downloads.len() > crate::storage::MAX_DOWNLOADS {
                    let excess = self.memory_downloads.len() - crate::storage::MAX_DOWNLOADS;
                    let dropped: Vec<DownloadEntry> =
                        self.memory_downloads.drain(0..excess).collect();
                    for dropped_entry in &dropped {
                        self.memory_download_bytes.remove(&dropped_entry.id);
                    }
                }
                Ok(entry)
            }
        }
    }

    /// Bytes recorded for the non-profile in-memory entry `id`
    /// (`Some` only between download and remove/clear). Profile entries
    /// live in files under the profile's `downloads/` directory instead.
    pub fn download_bytes(&self, id: &str) -> Option<&[u8]> {
        self.memory_download_bytes.get(id).map(Vec::as_slice)
    }

    /// Remove the download entry `id`. Returns `true` when an entry was
    /// removed (and, for a profile browser, successfully persisted);
    /// the downloaded file/bytes are dropped best-effort.
    pub fn remove_download(&mut self, id: &str) -> bool {
        match &self.profile {
            Some(profile) => profile.remove_download(id),
            None => {
                let original_len = self.memory_downloads.len();
                self.memory_downloads.retain(|entry| entry.id != id);
                self.memory_download_bytes.remove(id);
                self.memory_downloads.len() != original_len
            }
        }
    }

    /// Clear the whole download queue. For a profile browser this
    /// persists an empty queue and deletes the recorded files
    /// best-effort; otherwise the in-memory metadata and bytes go away.
    pub fn clear_downloads(&mut self) -> Result<()> {
        match &self.profile {
            Some(profile) => profile.clear_downloads(),
            None => {
                self.memory_downloads.clear();
                self.memory_download_bytes.clear();
                Ok(())
            }
        }
    }

    pub fn viewport(&self) -> Viewport {
        Viewport {
            width: self.config.viewport_width.max(1) as f32,
            height: self.config.viewport_height.max(1) as f32,
        }
    }

    pub fn set_viewport(&mut self, width: u32, height: u32) -> Result<()> {
        self.config.viewport_width = width.max(1);
        self.config.viewport_height = height.max(1);
        if self.active_page().is_some() {
            self.with_page_session(|_| ())?;
        }
        Ok(())
    }

    pub fn scroll_to(&mut self, x: f32, y: f32) -> Result<(f32, f32)> {
        self.with_page_session(|session| {
            session.scroll_to(x, y);
            session.scroll()
        })
    }

    pub fn scroll_by(&mut self, dx: f32, dy: f32) -> Result<(f32, f32)> {
        self.with_page_session(|session| {
            session.scroll_by(dx, dy);
            session.scroll()
        })
    }

    pub fn element_at(&mut self, x: f32, y: f32) -> Result<Option<ElementInfo>> {
        self.with_page_session(|session| session.element_at(x, y))
    }

    pub fn element(&mut self, selector: &str) -> Result<Option<ElementInfo>> {
        self.with_page_session(|session| session.find(selector))
    }

    pub fn elements(&mut self, selector: &str) -> Result<Vec<ElementInfo>> {
        self.with_page_session(|session| {
            session
                .page()
                .select_all(selector)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|node| session.element_info(node))
                .collect()
        })
    }

    pub fn element_info_node(&mut self, index: usize) -> Result<Option<ElementInfo>> {
        self.with_page_session(|session| {
            session.element_info(crate::engine::dom::NodeId::from_index(index))
        })
    }

    pub fn node_outer_html(&mut self, index: usize) -> Result<Option<String>> {
        self.with_page_session(|session| {
            let document = &session.page().document;
            if index >= document.node_count() {
                return None;
            }
            Some(document.serialize_node(crate::engine::dom::NodeId::from_index(index)))
        })
    }

    pub fn node_attributes(&mut self, index: usize) -> Result<Vec<(String, String)>> {
        self.with_page_session(|session| {
            let document = &session.page().document;
            document
                .element(crate::engine::dom::NodeId::from_index(index))
                .map(|element| {
                    element
                        .attributes
                        .iter()
                        .map(|attribute| (attribute.name.clone(), attribute.value.clone()))
                        .collect()
                })
                .unwrap_or_default()
        })
    }

    pub fn node_query_in(&mut self, root: usize, selector: &str, all: bool) -> Result<Vec<usize>> {
        self.with_page_session(|session| {
            let document = &session.page().document;
            let root = crate::engine::dom::NodeId::from_index(root);
            let nodes = if all {
                document
                    .query_selector_all(root, selector)
                    .unwrap_or_default()
            } else {
                document
                    .query_selector(root, selector)
                    .ok()
                    .flatten()
                    .into_iter()
                    .collect()
            };
            nodes.into_iter().map(|node| node.index()).collect()
        })
    }

    /// Build a unique CSS selector path (`div:nth-of-type(2) > a`) for a node.
    pub fn node_selector(&mut self, index: usize) -> Result<Option<String>> {
        self.with_page_session(|session| {
            node_selector_path(
                &session.page().document,
                crate::engine::dom::NodeId::from_index(index),
            )
        })
    }

    pub fn scroll_element_into_view(&mut self, selector: &str) -> Result<bool> {
        self.with_page_session(|session| {
            let Some(node) = session.page().select(selector).ok().flatten() else {
                return false;
            };
            session.scroll_into_view(node)
        })
    }

    pub fn click(&mut self, x: f32, y: f32) -> Result<InputResult> {
        self.click_with_button(x, y, MouseButton::Left)
    }

    pub fn click_with_button(
        &mut self,
        x: f32,
        y: f32,
        button: MouseButton,
    ) -> Result<InputResult> {
        let (result, pending) = self.with_page_session(|session| {
            let result = session.click_with_button(x, y, button);
            let pending = session.take_pending_download();
            (result, pending)
        })?;
        // Always replace (not just on `Some`): a non-download click
        // supersedes any download intent recorded by an earlier click.
        self.pending_download = pending;
        Ok(result)
    }

    /// Click and return any navigation the click requested (links, submit
    /// buttons). Callers decide whether to follow it.
    pub fn click_with_navigation(
        &mut self,
        x: f32,
        y: f32,
        button: MouseButton,
    ) -> Result<(InputResult, Option<crate::interaction::Navigation>)> {
        let (result, navigation, pending) = self.with_page_session(|session| {
            let result = session.click_with_button(x, y, button);
            let navigation = session.take_navigation();
            let pending = session.take_pending_download();
            (result, navigation, pending)
        })?;
        // Record any `<a download>` intent alongside the navigation so
        // `navigate_navigation` can convert it into a download instead
        // of following it. The navigation itself is still returned,
        // preserving the existing caller contract. Always replace
        // (not just on `Some`): a non-download click supersedes any
        // download intent recorded by an earlier click.
        self.pending_download = pending;
        Ok((result, navigation))
    }

    /// Pending navigation recorded for the active tab (e.g. by a link
    /// click or an Enter form submission in an earlier call), if any.
    /// Peeks at the state stored on the tab without consuming it or
    /// recreating a page session.
    pub fn pending_navigation(&mut self) -> Option<Navigation> {
        self.tabs
            .get(self.active)
            .and_then(|tab| tab.interaction_state.as_ref())
            .and_then(|state| state.pending_navigation.clone())
    }

    pub fn double_click(&mut self, x: f32, y: f32) -> Result<InputResult> {
        self.with_page_session(|session| session.double_click(x, y))
    }

    pub fn hover(&mut self, x: f32, y: f32) -> Result<InputResult> {
        self.with_page_session(|session| session.hover(x, y))
    }

    pub fn wheel(&mut self, x: f32, y: f32, delta_x: f32, delta_y: f32) -> Result<InputResult> {
        self.with_page_session(|session| session.wheel(x, y, delta_x, delta_y))
    }

    pub fn press_key(&mut self, key: &str) -> Result<InputResult> {
        self.with_page_session(|session| session.press_key(key))
    }

    pub fn type_text(&mut self, text: &str) -> Result<InputResult> {
        self.with_page_session(|session| session.type_text(text))
    }

    pub fn accessibility_tree(&mut self) -> Result<AccessibilityNode> {
        self.with_page_session(|session| session.accessibility_tree())
    }

    pub fn dom_snapshot(&mut self) -> Result<DomSnapshot> {
        self.with_page_session(|session| session.dom_snapshot())
    }

    pub fn extract(&mut self) -> Result<ExtractedPage> {
        self.with_page_session(|session| extract_page(session.page()))
    }

    pub fn evaluate(&mut self, code: &str) -> Result<serde_json::Value> {
        self.with_page_session(|session| session.evaluate(code))?
    }

    fn with_page_session<R>(&mut self, action: impl FnOnce(&mut PageSession) -> R) -> Result<R> {
        let index = self.active;
        let viewport = self.viewport();
        let (page, scroll_x, scroll_y, interaction_state) = {
            let tab = self
                .tabs
                .get(index)
                .ok_or_else(|| NxError::Browser("no active tab".to_owned()))?;
            let page = tab
                .page
                .clone()
                .ok_or_else(|| NxError::Browser("active tab has no page".to_owned()))?;
            (
                page,
                tab.scroll_x,
                tab.scroll_y,
                tab.interaction_state.clone(),
            )
        };
        let mut session = PageSession::new(page, viewport);
        session.scroll_to(scroll_x, scroll_y);
        if let Some(state) = interaction_state {
            session.restore_state(state);
        }
        let result = action(&mut session);
        let (scroll_x, scroll_y) = session.scroll();
        let interaction_state = session.capture_state();
        let session_storage = session.session_storage().clone();
        let local_storage = session.local_storage().clone();
        let origin = session.page().url.origin().ascii_serialization();
        let title = session.page().title();
        let page = session.into_page();
        {
            let tab = &mut self.tabs[index];
            tab.scroll_x = scroll_x;
            tab.scroll_y = scroll_y;
            tab.session_storage = session_storage;
            tab.title = title;
            tab.page = Some(page);
            tab.interaction_state = Some(interaction_state);
        }
        if let Some(profile) = &self.profile {
            let _ = profile.save_local_storage(&origin, &local_storage);
            let _ = profile.save_cookies(&self.client.cookie_records());
        }
        // Crash recovery (v1): rewrite the whole snapshot alongside the
        // local-storage save so session-storage mutations made by the
        // action (e.g. `evaluate`/`click`) survive without `Drop`.
        self.autosave_profile_session();
        Ok(result)
    }

    fn script_options(
        &self,
        local_storage: HashMap<String, String>,
        session_storage: HashMap<String, String>,
        indexeddb_dir: Option<std::path::PathBuf>,
    ) -> ScriptOptions {
        ScriptOptions {
            enabled: self.config.javascript_enabled,
            user_agent: self.config.user_agent.clone(),
            max_runtime: Duration::from_millis(self.config.javascript_max_runtime_ms),
            viewport_width: self.config.viewport_width as f64,
            viewport_height: self.config.viewport_height as f64,
            local_storage,
            session_storage,
            indexeddb_dir,
            storage_quota_bytes: self.config.storage_quota_bytes,
        }
    }

    async fn load_into_tab(&self, tab: &mut Tab, url: Url) -> Result<Page> {
        let request = Request::get(url);
        self.load_request_into_tab(tab, request).await
    }

    async fn load_request_into_tab(&self, tab: &mut Tab, request: Request) -> Result<Page> {
        let mut page = Page::load_request(&self.client, request).await?;
        let origin = page.url.origin().ascii_serialization();
        let local_storage = match &self.profile {
            Some(profile) => profile.load_local_storage(&origin)?,
            None => HashMap::new(),
        };
        let indexeddb_dir = match &self.profile {
            Some(profile) => Some(profile.indexeddb_dir(&origin)?),
            None => None,
        };
        let options =
            self.script_options(local_storage, tab.session_storage.clone(), indexeddb_dir);
        let (result, session) = run_page_scripts_persistent(
            &page.url,
            &mut page.document,
            Some(Arc::clone(&self.client)),
            &options,
        )
        .await;
        page.console = result.console;
        page.script_errors = result.errors;
        page.canvases = result.canvases;
        page.set_script_session(session.map(Arc::new));
        tab.session_storage = result.session_storage;

        // Session-snapshot autosave is deferred to callers, which invoke
        // it after this detached tab is finalised and reinserted into
        // `self.tabs` (saving here would serialise a stale/empty list).
        if let Some(profile) = &self.profile {
            profile.save_local_storage(&origin, &result.local_storage)?;
            profile.save_cookies(&self.client.cookie_records())?;
            profile.append_history(page.url.as_str(), page.title().as_deref())?;
        }
        tab.title = page.title();
        Ok(page)
    }

    /// Load a URL without creating a persistent tab.
    pub async fn open(&self, url: &str) -> Result<Page> {
        let url = parse_url(url)?;
        let mut tab = Tab::empty(TabId(0));
        self.load_into_tab(&mut tab, url).await
    }

    /// Load a page from in-memory markup and run inline scripts.
    pub fn load_html(&self, url: &str, html: &str) -> Result<Page> {
        let url: Url = parse_url(url)?;
        Ok(self.load_offline(url, html))
    }

    fn load_offline(&self, url: Url, html: &str) -> Page {
        let mut page = Page::from_html(url, html);
        let options = self.script_options(HashMap::new(), HashMap::new(), None);
        let (result, session) =
            run_page_scripts_inline_persistent(&page.url, &mut page.document, &options);
        page.console = result.console;
        page.script_errors = result.errors;
        page.canvases = result.canvases;
        page.set_script_session(session.map(Arc::new));
        page
    }

    /// Open a URL in a new tab.
    pub async fn open_tab(&mut self, url: &str) -> Result<TabId> {
        self.check_tab_limit()?;
        let url = parse_url(url)?;
        let id = TabId(self.next_tab_id);
        self.next_tab_id += 1;
        let mut tab = Tab::empty(id);
        let page = self.load_into_tab(&mut tab, url).await?;
        tab.history = vec![page.url.clone()];
        tab.history_index = 0;
        tab.title = page.title();
        tab.page = Some(page);
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
        self.autosave_profile_session();
        Ok(id)
    }

    /// Create an empty `about:blank` tab.
    pub fn new_blank_tab(&mut self) -> Result<TabId> {
        self.check_tab_limit()?;
        let id = TabId(self.next_tab_id);
        self.next_tab_id += 1;
        let mut tab = Tab::empty(id);
        if let Ok(url) = Url::parse("about:blank") {
            tab.page = Some(self.load_offline(url, "<html><head></head><body></body></html>"));
        }
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
        self.autosave_profile_session();
        Ok(id)
    }

    pub fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    fn check_tab_limit(&self) -> Result<()> {
        let limit = self.config.max_tabs.max(1);
        if self.tabs.len() >= limit {
            return Err(NxError::Browser(format!("tab limit reached ({limit})")));
        }
        Ok(())
    }

    pub fn switch_tab(&mut self, id: TabId) -> bool {
        if let Some(index) = self.tabs.iter().position(|tab| tab.id == id) {
            self.active = index;
            true
        } else {
            false
        }
    }

    pub fn close_tab(&mut self, id: TabId) -> bool {
        let Some(index) = self.tabs.iter().position(|tab| tab.id == id) else {
            return false;
        };
        self.tabs.remove(index);
        if self.tabs.is_empty() {
            self.active = 0;
        } else if index < self.active {
            self.active -= 1;
        } else if self.active >= self.tabs.len() {
            self.active = self.tabs.len() - 1;
        }
        true
    }

    /// Navigate the active tab, recording a new history entry.
    pub async fn navigate(&mut self, url: &str) -> Result<Page> {
        let url = parse_url(url)?;
        let request = Request::get(url);
        self.navigate_request(request).await
    }

    /// Follow a click-generated navigation (link GET or form GET/POST).
    /// A navigation that came from an `<a download>` activation (recorded
    /// by the preceding click) is converted into a download instead:
    /// the current page is returned unchanged and a queue entry is
    /// recorded (see [`Self::download_url`]).
    pub async fn navigate_navigation(
        &mut self,
        navigation: crate::interaction::Navigation,
    ) -> Result<Page> {
        let is_anchor_download = navigation.method == "GET"
            && self
                .pending_download
                .as_ref()
                .is_some_and(|pending| pending.url == navigation.url);
        if is_anchor_download {
            let pending = self.pending_download.take().expect("checked above");
            self.download_url(&pending.url, pending.filename.as_deref())
                .await?;
            return self.active_page().cloned().ok_or_else(|| {
                NxError::Browser("download completed but active tab has no page".to_owned())
            });
        }
        let url = parse_url(&navigation.url)?;
        let request =
            Page::navigation_request(url, &navigation.method, navigation.body.as_deref())?;
        self.navigate_request(request).await
    }

    async fn navigate_request(&mut self, request: Request) -> Result<Page> {
        // An explicit navigation supersedes any recorded anchor download.
        self.pending_download = None;
        if self.tabs.is_empty() {
            return Err(NxError::Browser("no active tab".to_owned()));
        }
        let index = self.active;
        let mut tab = self.tabs.remove(index);
        tab.history.truncate(tab.history_index + 1);
        let result = self.load_request_into_tab(&mut tab, request).await;
        let page = match result {
            Ok(page) => page,
            Err(error) => {
                self.tabs.insert(index, tab);
                return Err(error);
            }
        };
        tab.history.push(page.url.clone());
        tab.history_index = tab.history.len() - 1;
        tab.title = page.title();
        tab.page = Some(page.clone());
        tab.interaction_state = None;
        self.tabs.insert(index, tab);
        self.autosave_profile_session();
        Ok(page)
    }

    pub async fn back(&mut self) -> Result<Option<Page>> {
        if self.tabs.is_empty() {
            return Err(NxError::Browser("no active tab".to_owned()));
        }
        let index = self.active;
        let mut tab = self.tabs.remove(index);
        if tab.history_index == 0 {
            self.tabs.insert(index, tab);
            return Ok(None);
        }
        tab.history_index -= 1;
        let target = tab.history_index;
        let url = tab.history[target].clone();
        let result = self.load_into_tab(&mut tab, url).await;
        match result {
            Ok(page) => {
                tab.title = page.title();
                tab.page = Some(page.clone());
                tab.interaction_state = None;
                self.tabs.insert(index, tab);
                self.autosave_profile_session();
                Ok(Some(page))
            }
            Err(error) => {
                tab.history_index = target + 1;
                self.tabs.insert(index, tab);
                Err(error)
            }
        }
    }

    pub async fn forward(&mut self) -> Result<Option<Page>> {
        if self.tabs.is_empty() {
            return Err(NxError::Browser("no active tab".to_owned()));
        }
        let index = self.active;
        let mut tab = self.tabs.remove(index);
        if tab.history_index + 1 >= tab.history.len() {
            self.tabs.insert(index, tab);
            return Ok(None);
        }
        tab.history_index += 1;
        let target = tab.history_index;
        let url = tab.history[target].clone();
        let result = self.load_into_tab(&mut tab, url).await;
        match result {
            Ok(page) => {
                tab.title = page.title();
                tab.page = Some(page.clone());
                tab.interaction_state = None;
                self.tabs.insert(index, tab);
                self.autosave_profile_session();
                Ok(Some(page))
            }
            Err(error) => {
                tab.history_index = target - 1;
                self.tabs.insert(index, tab);
                Err(error)
            }
        }
    }

    pub async fn reload(&mut self) -> Result<Page> {
        if self.tabs.is_empty() {
            return Err(NxError::Browser("no active tab".to_owned()));
        }
        let index = self.active;
        let mut tab = self.tabs.remove(index);
        let Some(url) = tab.url().cloned() else {
            self.tabs.insert(index, tab);
            return Err(NxError::Browser("active tab has no page".to_owned()));
        };
        let result = self.load_into_tab(&mut tab, url).await;
        match result {
            Ok(page) => {
                tab.title = page.title();
                tab.page = Some(page.clone());
                tab.interaction_state = None;
                self.tabs.insert(index, tab);
                self.autosave_profile_session();
                Ok(page)
            }
            Err(error) => {
                self.tabs.insert(index, tab);
                Err(error)
            }
        }
    }

    /// Save all tabs, their history and session storage to a JSON file.
    pub fn save_session(&self, path: &Path) -> Result<()> {
        let data = SessionData {
            active: self.active,
            tabs: self
                .tabs
                .iter()
                .map(|tab| SessionTab {
                    url: tab
                        .url()
                        .map(|url| url.to_string())
                        .unwrap_or_else(|| "about:blank".to_owned()),
                    history: tab.history.iter().map(Url::to_string).collect(),
                    history_index: tab.history_index,
                    session_storage: tab.session_storage.clone(),
                    scroll_x: tab.scroll_x,
                    scroll_y: tab.scroll_y,
                })
                .collect(),
        };
        let bytes = serde_json::to_vec_pretty(&data)
            .map_err(|error| NxError::Storage(format!("serialize session: {error}")))?;
        write_atomic(path, &bytes)
    }

    pub fn save_profile_session(&self) -> Result<()> {
        let Some(profile) = &self.profile else {
            return Err(NxError::Browser("no profile is active".to_owned()));
        };
        self.save_session(&profile.session_path())
    }

    /// Best-effort crash-recovery autosave of the whole profile session
    /// snapshot. No-op without a profile or with no tabs (mirroring
    /// `Drop`); errors are swallowed like the existing `Drop` /
    /// `with_page_session` saves so a snapshot failure never fails an
    /// otherwise successful load or interaction. Each call rewrites the
    /// entire snapshot atomically.
    fn autosave_profile_session(&self) {
        if self.profile.is_some() && !self.tabs.is_empty() {
            let _ = self.save_profile_session();
        }
    }

    /// Restore tabs from a saved session file, loading each tab's page.
    pub async fn restore_session(&mut self, path: &Path) -> Result<()> {
        let bytes = read_locked(path)?
            .ok_or_else(|| NxError::Storage(format!("session not found: {}", path.display())))?;
        let data: SessionData = serde_json::from_slice(&bytes)
            .map_err(|error| NxError::Storage(format!("parse session: {error}")))?;
        self.tabs.clear();
        for saved in data.tabs {
            let history: Vec<Url> = saved
                .history
                .iter()
                .filter_map(|url| Url::parse(url).ok())
                .collect();
            let mut tab = Tab::empty(TabId(self.next_tab_id));
            self.next_tab_id += 1;
            tab.history = history;
            tab.history_index = saved.history_index.min(tab.history.len().saturating_sub(1));
            tab.session_storage = saved.session_storage;
            tab.scroll_x = saved.scroll_x.max(0.0);
            tab.scroll_y = saved.scroll_y.max(0.0);
            let url = tab
                .history
                .get(tab.history_index)
                .cloned()
                .or_else(|| Url::parse(&saved.url).ok());
            if let Some(url) = url {
                let page = self.load_into_tab(&mut tab, url).await?;
                tab.title = page.title();
                tab.page = Some(page);
            }
            self.tabs.push(tab);
        }
        self.active = data.active.min(self.tabs.len().saturating_sub(1));
        // Persist any session-storage mutations made by scripts run
        // while restoring (no-op for non-profile browsers).
        self.autosave_profile_session();
        Ok(())
    }

    pub async fn restore_profile_session(&mut self) -> Result<()> {
        let Some(profile) = &self.profile else {
            return Err(NxError::Browser("no profile is active".to_owned()));
        };
        let path = profile.session_path();
        if !path.exists() {
            return Ok(());
        }
        self.restore_session(&path).await
    }

    /// Render a loaded page into an RGBA image.
    pub async fn render(&self, page: &Page, options: RenderOptions) -> Result<RenderedPage> {
        render_page(page, &self.client, options).await
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        if let Some(profile) = &self.profile
            && !self.tabs.is_empty()
        {
            let _ = self.save_session(&profile.session_path());
        }
    }
}

/// `report.pdf` + 2 -> `report-2.pdf` (no extension -> `name-2`).
fn suffixed_filename(filename: &str, suffix: u32) -> String {
    match filename.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() && !extension.is_empty() => {
            format!("{stem}-{suffix}.{extension}")
        }
        _ => format!("{filename}-{suffix}"),
    }
}

/// Extract the filename from a `Content-Disposition` header value.
/// Handles `filename="..."` / `filename=token` and the RFC 5987
/// `filename*=charset''percent-encoded` form (which wins when both are
/// present). Deliberately simple: no whitespace folding or charset
/// transcoding beyond percent-decoding as UTF-8 lossy.
fn content_disposition_filename(header: &str) -> Option<String> {
    let mut plain: Option<String> = None;
    for part in header.split(';') {
        let part = part.trim();
        let Some((name, value)) = part.split_once('=') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        if name == "filename*" {
            let encoded = match value.split("''").nth(1) {
                Some(rest) => rest,
                None => value.trim_matches('"'),
            };
            let decoded = percent_decode(encoded).trim().trim_matches('"').to_owned();
            if !decoded.is_empty() {
                return Some(decoded);
            }
        } else if name == "filename" && plain.is_none() {
            let unquoted = value
                .strip_prefix('"')
                .and_then(|rest| rest.strip_suffix('"'))
                .unwrap_or(value)
                .replace("\\\"", "\"")
                .replace("\\\\", "\\");
            let unquoted = unquoted.trim().to_owned();
            if !unquoted.is_empty() {
                plain = Some(unquoted);
            }
        }
    }
    plain
}

fn node_selector_path(
    doc: &crate::engine::dom::Document,
    node: crate::engine::dom::NodeId,
) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut current = Some(node);
    while let Some(id) = current {
        if id == doc.document_node() {
            break;
        }
        let tag = doc.tag_name(id)?;
        if let Some(existing) = doc.get_attribute(id, "id") {
            parts.push(format!("#{existing}"));
            break;
        }
        let parent = doc.parent(id)?;
        let mut total = 0usize;
        let mut position = 0usize;
        for &sibling in doc.children(parent) {
            if doc.tag_name(sibling) == Some(tag) {
                total += 1;
                if sibling == id {
                    position = total;
                }
            }
        }
        parts.push(if total > 1 {
            format!("{tag}:nth-of-type({position})")
        } else {
            tag.to_owned()
        });
        current = Some(parent);
    }
    parts.reverse();
    (!parts.is_empty()).then(|| parts.join(" > "))
}
