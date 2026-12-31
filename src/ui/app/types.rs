//! Private supporting types for XionApp.
//!
//! Defines internal structs used by the application state, such as paginated
//! entry buffers, UI sub-states, and utility helpers.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::AtomicUsize};
use std::time::{Duration, Instant};

use directories::UserDirs;
use iced::widget::image;
use sysinfo::Disks;

use crate::core::AppResult;
use crate::filesystem::{FileOperationKind, FileWatcher, FsEntry, Page, WatchEvent};
use crate::i18n::{t, tf};
use crate::services::{
    FavoritesService, PreviewImageService, SearchIndex, ThumbnailService, VirtualWindow,
};
use crate::ui::{AclEntry, DiffLine, GrepResult, NETWORK_ROUTE, RECENT_ROUTE, RouteKind};

// ── Paginated entry buffer ────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub(super) struct PagedEntries {
    pub(super) total: usize,
    pub(super) items: Vec<Option<FsEntry>>,
    pub(super) loaded_pages: HashSet<usize>,
    pub(super) page_size: usize,
}

impl PagedEntries {
    pub(super) fn new(total: usize, page_size: usize) -> Self {
        Self {
            total,
            items: vec![None; total],
            loaded_pages: HashSet::new(),
            page_size: page_size.max(1),
        }
    }

    pub(super) fn reset(&mut self) {
        self.total = 0;
        self.items.clear();
        self.loaded_pages.clear();
    }

    pub(super) fn apply_page(&mut self, page_index: usize, page: Page<FsEntry>) {
        if self.total != page.total || self.items.len() != page.total {
            *self = Self::new(page.total, self.page_size);
        }

        for (index, entry) in page.items.into_iter().enumerate() {
            let target_index = page.offset + index;
            if target_index < self.items.len() {
                self.items[target_index] = Some(entry);
            }
        }

        self.loaded_pages.insert(page_index);
    }

    pub(super) fn is_page_loaded(&self, page_index: usize) -> bool {
        self.loaded_pages.contains(&page_index)
    }

    pub(super) fn get(&self, index: usize) -> Option<&FsEntry> {
        self.items.get(index).and_then(|entry| entry.as_ref())
    }
}

// ── Grid & tab state ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy)]
pub(super) struct GridWindow {
    pub(super) window: VirtualWindow,
    pub(super) columns: usize,
    pub(super) total: usize,
}

#[derive(Debug, Clone)]
pub(super) struct TabState {
    pub(super) title: String,
    pub(super) path: PathBuf,
}

#[derive(Debug)]
pub(super) struct TabManager {
    pub(super) tabs: Vec<TabState>,
    pub(super) active: usize,
}

impl TabManager {
    pub(super) fn new(tabs: Vec<TabState>, active: usize) -> Self {
        Self {
            active: active.min(tabs.len().saturating_sub(1)),
            tabs,
        }
    }

    pub(super) fn active_path(&self) -> Option<&PathBuf> {
        self.tabs.get(self.active).map(|t| &t.path)
    }

    pub(super) fn set_active_path(&mut self, path: PathBuf) {
        if let Some(tab) = self.tabs.get_mut(self.active) {
            tab.path = path;
        }
    }

    pub(super) fn count(&self) -> usize {
        self.tabs.len()
    }
}

// ── Disk info ─────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug)]
pub(super) struct DiskUsage {
    pub(super) total: u64,
    pub(super) available: u64,
}

/// Cached disk usage to avoid calling Disks::new_with_refreshed_list() on every render frame.
/// Cache TTL: 10 seconds.
const DISK_CACHE_TTL: Duration = Duration::from_secs(10);

thread_local! {
    static DISK_CACHE: RefCell<Option<(Instant, Vec<(PathBuf, DiskUsage)>)>> =
        const { RefCell::new(None) };
}

fn refresh_disk_list() -> Vec<(PathBuf, DiskUsage)> {
    // sysinfo 0.40 returns an error only on a platform it does not support,
    // where 0.39 returned an empty list: keep the empty list.
    let Ok(disks) = Disks::new_with_refreshed_list() else {
        return Vec::new();
    };
    let mut list: Vec<(PathBuf, DiskUsage)> = disks
        .iter()
        .map(|disk| {
            (
                disk.mount_point().to_path_buf(),
                DiskUsage {
                    total: disk.total_space(),
                    available: disk.available_space(),
                },
            )
        })
        .collect();
    list.sort_by(|(a, _), (b, _)| a.cmp(b));
    list
}

pub(super) fn format_gigabytes(bytes: u64) -> u64 {
    const BYTES_PER_GB: f64 = 1_000_000_000.0;
    ((bytes as f64) / BYTES_PER_GB).round() as u64
}

/// A value re-read from the system no more often than a fixed interval.
///
/// Both users of this are called from `view`, which runs many times a second,
/// and both go to the operating system: `sysinfo` enumerating disks, `read_dir`
/// on the gvfs mount table. The two had grown as separate copies of the same
/// twelve lines.
struct TimedSnapshot<T: 'static> {
    cell: &'static std::thread::LocalKey<RefCell<Option<(Instant, T)>>>,
    ttl: Duration,
}

impl<T: Clone + 'static> TimedSnapshot<T> {
    /// The cached value, refreshing it through `refresh` if the TTL has passed.
    fn get(&self, refresh: impl FnOnce() -> T) -> T
    where
        T: Default,
    {
        self.cell.with(|cache| {
            let mut cache = cache.borrow_mut();
            let stale = cache
                .as_ref()
                .is_none_or(|(fetched_at, _)| fetched_at.elapsed() > self.ttl);
            if stale {
                *cache = Some((Instant::now(), refresh()));
            }
            cache
                .as_ref()
                .map(|(_, value)| value.clone())
                .unwrap_or_default()
        })
    }
}

/// Cached gvfs mount list.
///
/// Three seconds rather than the disks' ten: plugging in a phone or mounting a
/// share is a deliberate act, and waiting ten seconds to see it appear reads as
/// a bug.
const GVFS_CACHE_TTL: Duration = Duration::from_secs(3);

thread_local! {
    static GVFS_CACHE: RefCell<Option<(Instant, Vec<crate::services::gvfs::GvfsMount>)>> =
        const { RefCell::new(None) };
}

/// Locations mounted by gvfs, SMB shares, SFTP, phones, mounted archives.
pub(super) fn gvfs_mounts() -> Vec<crate::services::gvfs::GvfsMount> {
    TimedSnapshot {
        cell: &GVFS_CACHE,
        ttl: GVFS_CACHE_TTL,
    }
    .get(crate::services::gvfs::mounts)
}

/// Returns all mounted drives with their usage info, using the shared disk cache.
pub(super) fn all_drives() -> Vec<(PathBuf, DiskUsage)> {
    TimedSnapshot {
        cell: &DISK_CACHE,
        ttl: DISK_CACHE_TTL,
    }
    .get(refresh_disk_list)
}

pub(super) fn drive_label(root_path: &Path) -> String {
    let label = root_path.display().to_string();
    let name = if label.as_bytes().get(1) == Some(&b':') {
        &label[..2]
    } else {
        &label
    };
    tf("location_local_disk", &[("name", &name)])
}

/// The name of the tab at this position, counted from 1.
pub(super) fn this_pc(position: usize) -> String {
    let name = t("location_this_pc");
    if position == 1 {
        name.to_string()
    } else {
        format!("{name} {position}")
    }
}

/// The result of a recursive directory-size walk.
#[derive(Debug, Clone, Copy)]
pub(super) struct DirSize {
    pub(super) bytes: u64,
    /// The walk stopped on a depth or file-count limit: `bytes` is a floor.
    pub(super) truncated: bool,
}

// ── Clipboard ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClipboardKind {
    Copy,
    Cut,
}

#[derive(Debug, Default, Clone)]
pub(super) struct ClipboardState {
    pub(super) kind: Option<ClipboardKind>,
    /// Ordered, because file operations report their results in this order.
    pub(super) items: Vec<PathBuf>,
    /// The same paths, for membership tests. Every visible row asks "am I cut?"
    /// on every rebuild; against the Vec that was a linear scan per row, so a
    /// 5 000-path cut cost 200 000 comparisons per frame.
    lookup: std::collections::HashSet<PathBuf>,
}

impl ClipboardState {
    /// Replace the contents, keeping the ordered list and the lookup in step.
    pub(super) fn set(&mut self, kind: ClipboardKind, items: Vec<PathBuf>) {
        self.lookup = items.iter().cloned().collect();
        self.items = items;
        self.kind = Some(kind);
    }

    /// Whether `path` is in the clipboard as a cut.
    pub(super) fn is_cut(&self, path: &std::path::Path) -> bool {
        matches!(self.kind, Some(ClipboardKind::Cut)) && self.lookup.contains(path)
    }
}

// ── Rename dialog ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub(super) struct RenameDialog {
    pub(super) path: PathBuf,
    pub(super) input: String,
}

// ── Animated GIF preview ──────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub(super) struct AnimatedFrame {
    pub(super) handle: image::Handle,
    pub(super) delay: Duration,
}

#[derive(Debug, Clone)]
pub(super) struct AnimatedPreview {
    pub(super) path: PathBuf,
    pub(super) frames: Vec<AnimatedFrame>,
    pub(super) current: usize,
    pub(super) next_frame_at: Instant,
    pub(super) handle: image::Handle,
}

// ── File operation progress ───────────────────────────────────────────────────

#[derive(Debug)]
pub(super) struct FileOpProgress {
    pub(super) counter: Arc<AtomicUsize>,
    pub(super) total: usize,
    pub(super) kind: FileOperationKind,
}

// ── Drag & drop ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub(super) struct DragState {
    pub(super) items: Vec<PathBuf>,
}

// ── File watcher wrapper ──────────────────────────────────────────────────────

pub(super) struct FileWatcherHandle {
    pub(super) inner: Box<dyn FileWatcher>,
}

impl fmt::Debug for FileWatcherHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("FileWatcherHandle").finish()
    }
}

impl FileWatcherHandle {
    pub(super) fn new(inner: Box<dyn FileWatcher>) -> Self {
        Self { inner }
    }

    pub(super) fn watch(&mut self, path: &Path) -> AppResult<()> {
        self.inner.watch(path)
    }

    pub(super) fn unwatch(&mut self, path: &Path) -> AppResult<()> {
        self.inner.unwatch(path)
    }

    pub(super) fn poll(&mut self) -> AppResult<Vec<WatchEvent>> {
        self.inner.poll()
    }
}

// ── Search sub-state ──────────────────────────────────────────────────────────

#[derive(Debug, Default)]
pub(super) struct SearchState {
    pub(super) input: String,
    pub(super) index: Option<SearchIndex>,
    pub(super) index_path: Option<PathBuf>,
    pub(super) indexing: bool,
    pub(super) matches: Option<usize>,
}

// ── Pane resize state ─────────────────────────────────────────────────────────

#[derive(Debug)]
pub(super) struct PaneResizeState {
    pub(super) tree_height: f32,
    pub(super) tree_resizing: bool,
    pub(super) tree_resize_anchor: Option<(f32, f32)>,
    pub(super) preview_width: f32,
    pub(super) preview_resizing: bool,
    pub(super) preview_resize_anchor: Option<(f32, f32)>,
    /// Height of the terminal panel, dragged by its top border.
    ///
    /// It used to be a hard-coded 240 pixels, eleven lines once the tab strip
    /// was taken off. Enough for a command and its answer, far too little for a
    /// full-screen program: the `claude` interface was squashed with nothing to
    /// be done about it.
    pub(super) terminal_height: f32,
    pub(super) terminal_resizing: bool,
    pub(super) terminal_resize_anchor: Option<(f32, f32)>,
}

impl Default for PaneResizeState {
    fn default() -> Self {
        Self {
            tree_height: 150.0,
            tree_resizing: false,
            tree_resize_anchor: None,
            terminal_height: crate::ui::theme::layout::TERMINAL_DEFAULT_HEIGHT,
            terminal_resizing: false,
            terminal_resize_anchor: None,
            preview_width: 280.0,
            preview_resizing: false,
            preview_resize_anchor: None,
        }
    }
}

// ── Media state (thumbnails + previews) ───────────────────────────────────────

#[derive(Debug)]
pub(super) struct MediaState {
    pub(super) thumbnails: ThumbnailService,
    pub(super) thumbnail_handles: HashMap<PathBuf, image::Handle>,
    pub(super) thumbnails_in_flight: HashSet<PathBuf>,
    pub(super) thumbnail_misses: HashSet<PathBuf>,
    pub(super) previews: PreviewImageService,
    pub(super) preview_handles: HashMap<PathBuf, image::Handle>,
    pub(super) previews_in_flight: HashSet<PathBuf>,
    pub(super) preview_misses: HashSet<PathBuf>,
    pub(super) animated: Option<AnimatedPreview>,
}

impl MediaState {
    pub(super) fn new(thumbnails: ThumbnailService, previews: PreviewImageService) -> Self {
        Self {
            thumbnails,
            thumbnail_handles: HashMap::new(),
            thumbnails_in_flight: HashSet::new(),
            thumbnail_misses: HashSet::new(),
            previews,
            preview_handles: HashMap::new(),
            previews_in_flight: HashSet::new(),
            preview_misses: HashSet::new(),
            animated: None,
        }
    }
}

// ── Address validation cache ─────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AddressValidation {
    Directory,
    File,
    NotFound,
}

#[derive(Debug, Default)]
pub(super) struct AddressValidationCache {
    inner: RefCell<AddressValidationCacheInner>,
}

#[derive(Debug, Default)]
struct AddressValidationCacheInner {
    input: String,
    result: Option<AddressValidation>,
}

impl AddressValidationCache {
    pub(super) fn get(
        &self,
        input: &str,
        resolve: impl FnOnce() -> Option<PathBuf>,
    ) -> Option<AddressValidation> {
        let mut inner = self.inner.borrow_mut();
        if input != inner.input {
            inner.input = input.to_string();
            inner.result = resolve().map(|target| {
                if target.is_dir() {
                    AddressValidation::Directory
                } else if target.exists() {
                    AddressValidation::File
                } else {
                    AddressValidation::NotFound
                }
            });
        }
        inner.result
    }
}

// ── Terminal state ────────────────────────────────────────────────────────────

/// A tab of the terminal panel.
///
/// Emulation itself belongs to `iced_term`, backed by `alacritty_terminal`: a
/// real cell grid, with two-dimensional cursor positioning, the alternate
/// screen and keystrokes passed through untouched. The model written here knew
/// none of that (it stacked lines), which is why every full-screen program
/// rendered as mush.
#[derive(Default)]
pub(super) struct TerminalTab {
    pub(super) title: String,
    /// The emulator, present while the panel is open on this tab.
    pub(super) terminal: Option<iced_term::Terminal>,
    pub(super) cwd: Option<std::path::PathBuf>,
    /// What Xion has to say itself: a startup failure, for example.
    ///
    /// Kept apart from the screen: the grid belongs to the process, and
    /// injecting text into it would lie about what the program wrote.
    pub(super) notice: Option<String>,
}

// `iced_term::Terminal` is not `Debug`: it carries a render cache and the
// pseudo-terminal channel. Rather than removing `Debug` from all of `XionApp`,
// the tab reports what is observable about it.
impl std::fmt::Debug for TerminalTab {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TerminalTab")
            .field("title", &self.title)
            .field("live", &self.terminal.is_some())
            .field("cwd", &self.cwd)
            .field("notice", &self.notice)
            .finish()
    }
}

impl TerminalTab {
    /// What Xion has to say, when it cannot let the shell speak.
    pub(super) fn push_notice(&mut self, notice: String) {
        self.notice = Some(notice);
    }
}

#[derive(Debug)]
pub(super) struct TerminalState {
    pub(super) tabs: Vec<TerminalTab>,
    pub(super) active_tab: usize,
}

impl Default for TerminalState {
    fn default() -> Self {
        let default_tab = TerminalTab {
            title: "Terminal 1".to_string(),
            ..Default::default()
        };
        Self {
            tabs: vec![default_tab],
            active_tab: 0,
        }
    }
}

impl TerminalState {
    /// Ensure active_tab is within bounds.
    fn clamp_active(&mut self) {
        if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len().saturating_sub(1);
        }
    }

    /// Get a mutable reference to the active tab, inserting a default tab if empty.
    pub(super) fn active(&mut self) -> &mut TerminalTab {
        if self.tabs.is_empty() {
            self.tabs.push(TerminalTab::default());
            self.active_tab = 0;
        }
        self.clamp_active();
        &mut self.tabs[self.active_tab]
    }

    /// The active tab, or `None` when there is none.
    ///
    /// Used to return a reference to a static `LazyLock<TerminalTab>` to avoid
    /// the option. Now that a tab carries an emulator, and so a pseudo-terminal
    /// channel, it can no longer live in a static, and the caller is better
    /// placed than this module to decide what to show when there is nothing.
    pub(super) fn active_ref(&self) -> Option<&TerminalTab> {
        let index = self.active_tab.min(self.tabs.len().checked_sub(1)?);
        self.tabs.get(index)
    }

    // Delegate helpers to active tab for backward compat
    pub(super) fn push_notice(&mut self, notice: String) {
        self.active().push_notice(notice);
    }
}

// ── Properties dialog ─────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub(super) struct PropertiesDialog {
    pub(super) path: PathBuf,
    pub(super) size_bytes: Option<u64>,
    pub(super) created: Option<String>,
    pub(super) modified: Option<String>,
    pub(super) readonly: bool,
    pub(super) sha256: Option<String>,
    pub(super) computing_hash: bool,
    pub(super) selection_count: Option<usize>,
}

// ── Bulk rename ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub(super) struct BulkRenameState {
    pub(super) paths: Vec<PathBuf>,
    pub(super) find: String,
    pub(super) replace: String,
    pub(super) use_regex: bool,
    pub(super) previews: Vec<(String, String)>, // (original name, new name)
    pub(super) error: Option<String>,
}

// ── Archive browser ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ArchiveType {
    Zip,
    TarGz,
    SevenZ,
}

impl ArchiveType {
    /// The archive format of `path`, or `None` if it is not one we handle.
    ///
    /// This test used to exist in five places with four different answers. The
    /// context menu's copy looked only at the extension, so `archive.tar.gz`
    /// (extension `gz`) was never recognised, its `.tar.gz` fallback sat
    /// behind an `unwrap_or_else` that a `Some(false)` never reaches. And
    /// `detect_archive_type` answered `Zip` for anything it did not recognise,
    /// which is a guess, not an answer.
    pub(super) fn detect(path: &Path) -> Option<Self> {
        // `.tar.gz` is two extensions, so it is matched on the file name.
        let name = path.file_name()?.to_str()?.to_ascii_lowercase();
        if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
            return Some(Self::TarGz);
        }
        match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "zip" => Some(Self::Zip),
            "7z" => Some(Self::SevenZ),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct ArchiveBrowserState {
    pub(super) archive_path: PathBuf,
    pub(super) inner_path: String, // current folder within archive
    pub(super) entries: Vec<crate::ui::ArchiveEntry>,
    pub(super) archive_type: ArchiveType,
}

// ── Diff viewer ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub(super) struct DiffViewState {
    pub(super) path_a: PathBuf,
    pub(super) path_b: PathBuf,
    pub(super) lines: Vec<DiffLine>,
    pub(super) loading: bool,
}

// ── Hex viewer ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub(super) struct HexViewState {
    pub(super) path: PathBuf,
    pub(super) data: Vec<u8>,
    pub(super) offset: usize, // scroll offset in rows of 16 bytes
}

// ── Grep ──────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub(super) struct GrepState {
    pub(super) query: String,
    pub(super) root: PathBuf,
    pub(super) results: Vec<GrepResult>,
    pub(super) searching: bool,
}

// ── Permissions viewer ────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub(super) struct PermissionsViewState {
    pub(super) path: PathBuf,
    pub(super) entries: Vec<AclEntry>,
    pub(super) loading: bool,
    pub(super) error: Option<String>,
}

// ── Recents service ───────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub(super) struct RecentEntry {
    pub(super) path: PathBuf,
    pub(super) accessed: std::time::SystemTime,
}

#[derive(Debug, Default)]
pub(super) struct RecentsService {
    pub(super) entries: std::collections::VecDeque<RecentEntry>,
}

impl RecentsService {
    const MAX_ENTRIES: usize = 50;

    pub(super) fn record(&mut self, path: PathBuf) {
        // Remove existing entry for this path
        self.entries.retain(|e| e.path != path);
        self.entries.push_front(RecentEntry {
            path,
            accessed: std::time::SystemTime::now(),
        });
        if self.entries.len() > Self::MAX_ENTRIES {
            self.entries.pop_back();
        }
    }

    pub(super) fn list(&self) -> &std::collections::VecDeque<RecentEntry> {
        &self.entries
    }
}

// ── Column resize state ───────────────────────────────────────────────────────

#[derive(Debug)]
pub(super) struct ColumnResizeState {
    pub(super) column: &'static str,
    pub(super) start_x: f32,
    pub(super) start_width: f32,
}

// ── Dual pane ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub(super) struct PaneB {
    pub(super) path: PathBuf,
    pub(super) entries: Vec<crate::filesystem::FsEntry>,
    /// Entries the directory holds beyond the ones loaded, or 0.
    pub(super) truncated: usize,
    pub(super) is_loading: bool,
}

/// How many rows the second pane loads and draws.
///
/// It has no virtual windowing, so the view drew only the first 200 entries,
/// while the loader read the whole directory into memory, however large, and
/// said nothing about the ones it then dropped on the floor.
pub(super) const PANE_B_LIMIT: usize = 200;

// ── Scroll state ──────────────────────────────────────────────────────────────

#[derive(Debug, Default)]
pub(super) struct ScrollState {
    pub(super) offset: f32,
    pub(super) height: f32,
    pub(super) content_height: f32,
    pub(super) tree_offset: f32,
    pub(super) tree_height: f32,
}

// ── Undo stack ────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub(super) enum UndoAction {
    /// Files were copied to destination (undo = delete created copies)
    Copy { created: Vec<PathBuf> },
    /// Files were moved
    Move {
        original_paths: Vec<(PathBuf, PathBuf)>,
    }, // (source, destination) pairs
    /// A file was created
    FileCreated { path: PathBuf },
    /// A folder was created
    FolderCreated { path: PathBuf },
    /// A rename was done
    Renamed {
        old_path: PathBuf,
        new_path: PathBuf,
    },
}

#[derive(Debug, Default)]
pub(super) struct UndoStack {
    pub(super) actions: Vec<UndoAction>,
}

impl UndoStack {
    pub(super) fn push(&mut self, action: UndoAction) {
        if self.actions.len() >= 20 {
            self.actions.remove(0);
        }
        self.actions.push(action);
    }

    pub(super) fn pop(&mut self) -> Option<UndoAction> {
        self.actions.pop()
    }
}

/// Context stashed before an async file operation, to build undo actions on completion.
#[derive(Debug, Clone)]
pub(super) enum PendingUndoContext {
    /// Clipboard copy: sources and destination directory
    Copy {
        sources: Vec<PathBuf>,
        destination: PathBuf,
    },
    /// Clipboard move or cut: sources and destination directory
    Move {
        sources: Vec<PathBuf>,
        destination: PathBuf,
    },
    /// Rename: old path (new path comes from the report)
    Rename { old_path: PathBuf },
}

// ── Routing helpers ───────────────────────────────────────────────────────────

pub(super) fn build_default_favorites(persisted: &[PathBuf]) -> FavoritesService {
    let mut favorites = FavoritesService::default();
    if let Some(user_dirs) = UserDirs::new() {
        let candidates = [
            Some(user_dirs.home_dir().to_path_buf()),
            user_dirs.desktop_dir().map(|path| path.to_path_buf()),
            user_dirs.download_dir().map(|path| path.to_path_buf()),
            user_dirs.document_dir().map(|path| path.to_path_buf()),
            user_dirs.picture_dir().map(|path| path.to_path_buf()),
            user_dirs.audio_dir().map(|path| path.to_path_buf()),
            user_dirs.video_dir().map(|path| path.to_path_buf()),
        ];

        for candidate in candidates.into_iter().flatten() {
            if candidate.exists() {
                favorites.add(candidate);
            }
        }
    }
    // Restore user-added favorites from config
    for path in persisted {
        if path.exists() {
            favorites.add(path.clone());
        }
    }
    favorites
}

pub(super) fn root_path_for(path: &Path) -> Option<PathBuf> {
    if path.is_absolute() {
        path.ancestors()
            .last()
            .map(|ancestor| ancestor.to_path_buf())
    } else {
        None
    }
}

pub(super) fn is_network_path(path: &Path) -> bool {
    path.to_string_lossy().starts_with(NETWORK_ROUTE)
}

pub(super) fn is_recent_path(path: &Path) -> bool {
    path.to_string_lossy().starts_with(RECENT_ROUTE)
}

pub(super) fn route_kind_from_path(path: &Path) -> RouteKind {
    if is_network_path(path) {
        RouteKind::Network
    } else if is_recent_path(path) {
        RouteKind::Recent
    } else {
        RouteKind::Local(path.to_path_buf())
    }
}

// ── Menu state ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ContextSubmenu {
    Compress,
    Label,
}

/// Retired emulators, kept alive for one more pass.
///
/// `iced_term` **panics** when a terminal's channel closes while its
/// subscription is still alive: `terminal.rs` calls `panic!` instead of ending
/// the stream. Dropping a `Terminal` closes its channel, and iced only removes
/// its subscription after `update` returns, so the stream had time to see the
/// close and take a tokio thread down with it.
///
/// Retired emulators wait here until the subscription list has been recomputed
/// without them, then are destroyed on the next round, when nobody listens.
#[derive(Default)]
pub(super) struct RetiredTerminals(pub(super) Vec<iced_term::Terminal>);

impl std::fmt::Debug for RetiredTerminals {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("RetiredTerminals")
            .field(&self.0.len())
            .finish()
    }
}

/// The state of the preferences page while it is open.
#[derive(Debug, Default)]
pub(super) struct PreferencesState {
    pub(super) open: bool,
    pub(super) category: crate::ui::PreferencesCategory,
    /// The expanded sections, by key.
    ///
    /// The convention wants it that way ("expanded state is per-section and
    /// remembered while the page is open") and no more: the state dies with
    /// the window, it has no place in the configuration file.
    pub(super) expanded: std::collections::HashSet<String>,
    /// The id of the "Theme applied." toast on screen, if one is.
    ///
    /// Each theme change raises a new id, so the timer of an older toast
    /// cannot hide a newer one.
    pub(super) toast: Option<u64>,
    /// The last toast id handed out.
    pub(super) toast_counter: u64,
}

#[derive(Debug, Default)]
pub(super) struct MenuState {
    pub(super) context_open: bool,
    pub(super) context_position: Option<iced::Point>,
    /// Background context menu (right-click on empty space, no selection)
    pub(super) background_context_open: bool,
    /// Currently open submenu (Compress / Label)
    pub(super) context_submenu: Option<ContextSubmenu>,
    pub(super) history_open: bool,
    pub(super) history_position: Option<iced::Point>,
    /// The preferences page.
    ///
    /// It replaces the content area; it is not an overlay. It was a modal in
    /// its first version, which the Colony convention names explicitly as the
    /// counter-example: "it is not a modal, not a separate window, not a
    /// popover".
    pub(super) preferences: PreferencesState,
    /// The `⋯` menu at the end of the single header bar.
    ///
    /// Everything the old command bar showed as a permanent third row lives
    /// here: the clipboard verbs, the view toggles, the theme, the content
    /// search. Six kinds of thing had the same visual weight in that row; here
    /// they are grouped and separated.
    pub(super) overflow_open: bool,
}

// ── Dual-pane state ──────────────────────────────────────────────────────────

#[derive(Debug, Default)]
pub(super) struct DualPaneState {
    pub(super) enabled: bool,
    pub(super) pane_b: Option<PaneB>,
    pub(super) active: usize,
}

// ── Confirmation dialog ──────────────────────────────────────────────────────

/// What a confirmation dialog will carry out if the user accepts.
///
/// Only irreversible operations go through here. Anything recoverable, moving
/// to the trash, for instance, must not ask, or the prompt becomes noise the
/// user clicks through.
#[derive(Debug, Clone)]
pub(super) enum ConfirmedAction {
    /// Permanent deletion, bypassing the trash.
    DeletePermanently(Vec<std::path::PathBuf>),
}

#[derive(Debug, Clone)]
pub(super) struct ConfirmDialog {
    pub(super) title: String,
    pub(super) message: String,
    pub(super) confirm_label: String,
    pub(super) action: ConfirmedAction,
}

#[cfg(test)]
mod archive_type_tests {
    use super::*;

    /// Regression: the context menu tested only the extension, so a `.tar.gz`
    /// whose extension is `gz`, was never recognised as an archive.
    #[test]
    fn tar_gz_is_recognised() {
        assert_eq!(
            ArchiveType::detect(Path::new("/tmp/sauvegarde.tar.gz")),
            Some(ArchiveType::TarGz)
        );
        assert_eq!(
            ArchiveType::detect(Path::new("/tmp/sauvegarde.TAR.GZ")),
            Some(ArchiveType::TarGz)
        );
        assert_eq!(
            ArchiveType::detect(Path::new("/tmp/sauvegarde.tgz")),
            Some(ArchiveType::TarGz)
        );
    }

    #[test]
    fn zip_and_sevenz_are_recognised() {
        assert_eq!(
            ArchiveType::detect(Path::new("a.zip")),
            Some(ArchiveType::Zip)
        );
        assert_eq!(
            ArchiveType::detect(Path::new("a.ZIP")),
            Some(ArchiveType::Zip)
        );
        assert_eq!(
            ArchiveType::detect(Path::new("a.7z")),
            Some(ArchiveType::SevenZ)
        );
    }

    /// Regression: an unknown extension used to be answered `Zip`, a guess that
    /// sent the ZIP reader at a file that is not one.
    #[test]
    fn anything_else_is_not_an_archive() {
        for name in [
            "notes.txt",
            "image.png",
            "sans-extension",
            "archive.gz",
            ".gitignore",
        ] {
            assert_eq!(
                ArchiveType::detect(Path::new(name)),
                None,
                "{name} should not be seen as an archive"
            );
        }
    }
}

#[cfg(test)]
mod place_name_tests {
    use super::*;

    /// Regression: both names were written in French in the code, so an
    /// English window showed "Ce PC" and "Disque local (/)".
    #[test]
    fn tab_and_drive_names_come_from_the_translations() {
        let name = t("location_this_pc");
        assert_eq!(this_pc(1), name);
        assert_eq!(this_pc(3), format!("{name} 3"));
        for (drive, shown) in [("/", "/"), ("/home", "/home"), ("C:\\", "C:")] {
            assert_eq!(
                drive_label(Path::new(drive)),
                tf("location_local_disk", &[("name", &shown)])
            );
        }
    }
}
