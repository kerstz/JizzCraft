//! Application shell: state, command registry wiring, panels.

use crate::bench::{self, BenchState};
use crate::config::Config;
use crate::keys;
use crate::player_view::PlayerView;
use crate::theme::{
    self, ACCENT_INK, APP, BG, DANGER, FAINT, LINE, LINE_STRONG, MUTED, RAISED, S, SUNKEN, TEXT,
};
use crate::widgets;
use egui::{
    Align, Align2, Color32, CornerRadius, FontFamily, FontId, Layout, Rect, Sense, Stroke,
    StrokeKind, TextureHandle, Ui, UiBuilder, vec2,
};
use jizzcraft_core::scan::ScanReport;
use jizzcraft_core::{
    Db, Filter, HasLibrary, Media, MediaKind, Registry, SortKey, Stats, paths, register_core,
};
use jizzcraft_media::player::{PlayState, Player};
use jizzcraft_media::service::{Request, Thumb, ThumbService};
use serde_json::{Value, json};
#[cfg(feature = "network")]
mod browser;
#[cfg(feature = "network")]
mod downloads;
mod duplicates;
mod interop;
mod meta_ui;
mod move_folder;
mod onboarding;
mod organize;
#[cfg(feature = "network")]
mod play_flow;
#[cfg(feature = "network")]
mod send_card;
mod settings;
mod sidebar;
#[cfg(feature = "network")]
mod status_chip;
#[cfg(feature = "network")]
mod stream_open;
mod thumb_frame;
mod tools;
mod vault_ui;
pub(crate) use vault_ui::{DEFAULT_AUTOLOCK_MINUTES, MAX_AUTOLOCK_MINUTES};
#[cfg(feature = "network")]
mod web_pages;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

const PEACH_PNG: &[u8] = include_bytes!("../../../assets/icons/jizzcraft-512.png");
const VIEWER_PNG: &[u8] = include_bytes!("../../../assets/icons/viewer-256.png");

const TILE_W: f32 = 184.0;

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub db_path: Option<PathBuf>,
    /// Render one frame to this PNG and exit (README screenshots).
    pub screenshot: Option<PathBuf>,
    /// Import this folder at startup (dev and screenshots).
    pub import: Option<PathBuf>,
    /// Ephemeral config (never written to disk) instead of the user's.
    pub config: Option<Config>,
    /// Pre-select this tab ("library", "images", "videos", "favorites").
    pub tab: Option<String>,
    /// Open the n-th item of the current list on startup.
    pub open_index: Option<u64>,
    /// Commands to run once the startup import (if any) has finished.
    pub commands: Vec<(String, Value)>,
    /// Play this file for N seconds and print a performance report.
    pub bench: Option<(PathBuf, u32)>,
    /// Launched with the neutral "Viewer" identity: stay in discreet mode and
    /// keep the title neutral even if discreet mode is toggled off.
    pub disguised: bool,
    /// Interface language code from `--lang`; wins over the saved setting.
    pub lang: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tab {
    Library,
    Images,
    Videos,
    Favorites,
}

impl Tab {
    const ALL: [Tab; 4] = [Tab::Library, Tab::Images, Tab::Videos, Tab::Favorites];

    fn label(self) -> &'static str {
        match self {
            Tab::Library => "Library",
            Tab::Images => "Images",
            Tab::Videos => "Videos",
            Tab::Favorites => "Favorites",
        }
    }

    fn parse(s: &str) -> Option<Tab> {
        Tab::ALL
            .into_iter()
            .find(|t| t.label().eq_ignore_ascii_case(s))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ToastKind {
    Info,
    Error,
}

struct Toast {
    text: String,
    kind: ToastKind,
    until: Instant,
}

enum JobMsg {
    Scan(Result<(i64, ScanReport), String>),
    Folder(Option<PathBuf>),
    /// The folder dialog of the import window closed (None: cancelled).
    InteropFolder(Option<PathBuf>),
    Image {
        token: u64,
        result: Result<egui::ColorImage, String>,
    },
    Meta(i64, jizzcraft_core::MediaMeta),
    /// The start-up check found something that will stop files from playing.
    Codecs,
    /// The start-up integrity check failed.
    DbProblem {
        backup_kept: bool,
    },
    /// The export dialog of a playlist closed (None: cancelled).
    OrgExport(i64, Option<PathBuf>),
    /// A folder removal job ended: counts only, or an error.
    Removed {
        root: PathBuf,
        result: Result<jizzcraft_core::RemoveReport, String>,
    },
    /// A maintenance job finished: one-line summary or error.
    Done {
        label: &'static str,
        result: Result<String, String>,
    },
    /// The "where are the files now" dialog closed (None: cancelled).
    MovePicked {
        from: PathBuf,
        name: String,
        to: Option<PathBuf>,
    },
    /// The dry run of a folder move ended: counts, or a fixed sentence.
    MoveCounted {
        from: PathBuf,
        to: PathBuf,
        name: String,
        result: Result<jizzcraft_core::relocate::MoveReport, String>,
    },
}

const MAX_TEXTURES: usize = 256;
/// Thumbnail and preview cache ceiling for the daily start-up prune.
const CACHE_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// The cache prune runs at most once a day.
fn cache_prune_due(last: Option<u64>, now: u64) -> bool {
    last.is_none_or(|t| now.saturating_sub(t) >= 24 * 3600)
}
/// Largest side uploaded to the GPU for the viewer (wgpu default limit is 8192+).
const MAX_VIEW_SIDE: u32 = 8192;

/// On-screen buttons for what used to be keys only: `(label, command,
/// arguments, description)`. The key shown in each hint is looked up in
/// `keys.rs`; the description is used where a context has no key for it.
/// Library order is right to left, as the breadcrumb lays them out.
const LIBRARY_BUTTONS: [(&str, &str, &str, &str); 3] = [
    (
        "Triage",
        "triage.start",
        "{}",
        "Triage the inbox, one item at a time",
    ),
    (
        "Slideshow",
        "view.slideshow",
        r#"{"action":"toggle"}"#,
        "Start / stop the slideshow",
    ),
    ("Random", "view.random", "{}", "Open a random item"),
];
/// While a slideshow runs: stop it, pause or resume it.
const SLIDESHOW_BUTTONS: [(&str, &str, &str); 2] = [
    (
        "view.slideshow",
        r#"{"action":"stop"}"#,
        "Stop the slideshow",
    ),
    (
        "view.slideshow",
        r#"{"action":"pause"}"#,
        "Pause the slideshow",
    ),
];
/// One button per triage decision, left to right.
const TRIAGE_BUTTONS: [(&str, &str); 5] = [
    ("Keep", "triage.keep"),
    ("Hide", "triage.hide"),
    ("Favorite", "triage.fav"),
    ("Undo", "triage.undo"),
    ("Exit", "triage.exit"),
];

#[derive(Clone, Copy, PartialEq, Debug)]
enum Zoom {
    Fit,
    Scale(f32),
}

struct ImageView {
    /// Position in the filtered list.
    index: u64,
    name: String,
    token: u64,
    tex: Option<TextureHandle>,
    size: [u32; 2],
    error: Option<String>,
    zoom: Zoom,
    pan: egui::Vec2,
}

enum View {
    Library,
    Player(Box<PlayerView>),
    Image(Box<ImageView>),
}

struct ThumbTex {
    full: TextureHandle,
    blur: TextureHandle,
    size: [f32; 2],
    used: u64,
}

#[derive(Clone, Copy)]
enum ThumbState<'a> {
    Ready(&'a ThumbTex),
    Loading,
    Failed,
}

/// Window of the current list kept in memory (never the whole library).
#[derive(Default)]
struct Page {
    generation: u64,
    offset: u64,
    items: Vec<Media>,
}

/// Keyboard triage of the inbox. Nothing here deletes anything: hiding is a
/// reversible database flag.
/// Spring cleaning, minus the bin.
struct Triage {
    /// `(media id, list index, favorite, hidden, inbox)` before each action.
    undo: Vec<(i64, u64, bool, bool, bool)>,
    start_total: u64,
    done: u32,
}

#[derive(Default)]
struct Slideshow {
    active: bool,
    paused: bool,
    interval: u64,
    next_at: Option<Instant>,
}

pub struct JizzApp {
    ctx: egui::Context,
    db: Db,
    /// The library is newer than this build: opened read-only, with a banner.
    read_only: bool,
    /// Where the library is and the key it opens with (`None`: not encrypted).
    /// Every connection a job needs is opened through it.
    opener: jizzcraft_core::db::LibraryOpener,
    /// Thumbnail keys in vault mode.
    thumb_keys: Option<Arc<jizzcraft_core::vault::ThumbKeys>>,
    /// Count of running jobs that hold a connection (and so the key).
    jobs: Arc<std::sync::atomic::AtomicU32>,
    /// Set when the library is being locked: jobs stop between rows.
    lock_cancel: Arc<std::sync::atomic::AtomicBool>,
    /// The lock command ran: the root envelope picks it up after the frame.
    lock_requested: bool,
    /// A conversion the user confirmed in Settings; the root envelope takes
    /// it after the frame, closes the library and converts on a worker.
    convert_request: Option<crate::root::ConvertRequest>,
    /// Encryption dialogs and the clear-export warning.
    vault_ui: vault_ui::VaultUi,
    /// Inactivity clock of the automatic lock.
    autolock: vault_ui::AutoLock,
    registry: Rc<Registry<JizzApp>>,
    cfg: Config,
    persist_cfg: bool,
    opts: Options,

    view: View,
    view_token: u64,
    render_state: Option<egui_wgpu::RenderState>,
    bench: Option<BenchState>,
    tab: Tab,
    search: String,
    selected: Option<i64>,
    selected_index: Option<u64>,
    sort: SortKey,
    sort_desc: bool,
    last_cols: usize,
    scroll_to: Option<u64>,
    grid_scroll: (f32, f32),
    focus_search: bool,
    marker_cache: Option<(i64, u64, Vec<jizzcraft_core::Marker>)>,
    info_cache: Option<(i64, u64, jizzcraft_core::meta::MediaInfo)>,
    studio_cache: Option<(u64, Vec<jizzcraft_core::meta::Studio>)>,
    info_ui: meta_ui::InfoUi,
    alias_edit: Option<meta_ui::AliasEdit>,
    /// When the next item starts by itself (autoplay), if pending.
    autoplay_at: Option<Instant>,
    /// Funscript action counts for the inspector, read on worker threads
    /// (`None`: no usable script; absent: not asked yet).
    script_counts: HashMap<i64, Option<usize>>,
    script_tx: std::sync::mpsc::Sender<(i64, Option<usize>)>,
    script_rx: std::sync::mpsc::Receiver<(i64, Option<usize>)>,
    /// Applied built-in/saved view or folder filter (replaces the tab filter).
    extra: Option<Filter>,
    view_label: String,
    seed: u32,
    slideshow: Slideshow,
    triage: Option<Triage>,
    save_view: Option<String>,
    /// Folder waiting for the remove-from-library confirmation: `(root, name, items)`.
    remove_folder: Option<(PathBuf, String, u64)>,
    /// Cancel flag of the running folder-removal job, if any.
    remove_cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// A counted folder move waiting for confirmation.
    move_folder: Option<move_folder::MoveAsk>,
    sidebar: Option<sidebar::SidebarCache>,
    /// Playlists, categories, tags: marks, picker, undo (in memory only).
    org: organize::OrgState,
    tree_expanded: HashSet<PathBuf>,
    stats: Stats,
    total: u64,
    generation: u64,
    page: Page,

    tx: Sender<JobMsg>,
    rx: Receiver<JobMsg>,
    busy: u32,
    toasts: Vec<Toast>,
    show_docs: bool,
    /// Leaving fullscreen and minimizing in one frame can bring the
    /// fullscreen window back (seen on Windows): minimize on the next frame.
    pending_minimize: bool,
    #[cfg(feature = "network")]
    downloads: downloads::Downloads,
    /// Settings window (General page only in the offline edition).
    settings: settings::Settings,
    interop: interop::InteropUi,
    dup: duplicates::DupUi,
    #[cfg(feature = "network")]
    web_pages: web_pages::WebPages,
    #[cfg(feature = "network")]
    send_cards: send_card::SendCards,
    #[cfg(feature = "network")]
    browser: browser::Browser,
    #[cfg(feature = "network")]
    proxy_test: status_chip::ProxyTest,
    queue: Vec<(String, Value)>,

    thumbs: ThumbService,
    /// Every decode thread of this app (thumbnails and scrub previews). The
    /// root waits for it before it converts or shows "Locked".
    workers: jizzcraft_media::service::Workers,
    textures: HashMap<i64, ThumbTex>,
    thumb_failed: HashSet<i64>,
    meta_tried: HashSet<i64>,
    icon_peach: Arc<egui::IconData>,
    icon_viewer: Arc<egui::IconData>,
    peach: TextureHandle,
    viewer_icon: TextureHandle,
    last_title: String,
    frame_no: u64,
    /// `--screenshot`: the pending request, once sent.
    screenshot: Option<ScreenshotRequest>,
    idle_frames: u32,
}

impl HasLibrary for JizzApp {
    fn db(&mut self) -> &mut Db {
        &mut self.db
    }

    fn thumb_keys(&self) -> Option<Arc<jizzcraft_core::vault::ThumbKeys>> {
        self.thumb_keys.clone()
    }

    fn lock_vault(&mut self) -> bool {
        if self.opener.key.is_some() {
            self.lock_requested = true;
            self.ctx.request_repaint();
            true
        } else {
            false
        }
    }
}

/// Held by a job thread while it may use the library key; the root waits for
/// the count to reach zero before it shows "Locked". Dropping (also on a
/// panic) releases it.
pub(crate) struct JobTicket(Arc<std::sync::atomic::AtomicU32>);

impl JobTicket {
    fn new(counter: &Arc<std::sync::atomic::AtomicU32>) -> Self {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        JobTicket(Arc::clone(counter))
    }
}

impl Drop for JobTicket {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// An opened library handed to [`JizzApp::open`].
pub struct Library {
    pub(crate) db: Db,
    pub(crate) read_only: bool,
    pub(crate) opener: jizzcraft_core::db::LibraryOpener,
    pub(crate) thumb_keys: Option<Arc<jizzcraft_core::vault::ThumbKeys>>,
}

impl Library {
    /// A library that is not encrypted. A library written by a newer version
    /// opens read-only (banner).
    pub fn open_plain(path: &std::path::Path) -> Result<Library, String> {
        let opener = jizzcraft_core::db::LibraryOpener::new(path, None);
        let (db, read_only) = match opener.open() {
            Ok(db) => (db, false),
            Err(jizzcraft_core::Error::FutureSchema { .. }) => (
                opener
                    .open_read_only()
                    .map_err(|e| format!("cannot open library: {e}"))?,
                true,
            ),
            Err(e) => return Err(format!("cannot open library: {e}")),
        };
        Ok(Library {
            db,
            read_only,
            opener,
            thumb_keys: None,
        })
    }

    /// From a library opened again after a conversion.
    pub(crate) fn from_reopened(r: crate::root::Reopened) -> Library {
        Library {
            db: r.db,
            read_only: r.read_only,
            opener: r.opener,
            thumb_keys: r.thumb_keys,
        }
    }

    /// From the proof of a successful unlock (see `root::unlock_blocking`).
    pub(crate) fn from_unlocked(u: crate::root::Unlocked) -> Library {
        Library {
            db: u.db,
            read_only: u.read_only,
            opener: u.opener,
            thumb_keys: Some(u.thumb_keys),
        }
    }
}

impl crate::root::Lockable for JizzApp {
    fn vault_active(&self) -> bool {
        self.opener.key.is_some()
    }

    fn begin_lock(&mut self) {
        use std::sync::atomic::Ordering::SeqCst;
        // Jobs stop between rows; the folder removal has its own flag.
        self.lock_cancel.store(true, SeqCst);
        if let Some(c) = &self.remove_cancel {
            c.store(true, SeqCst);
        }
        self.cancel_pending_streams();
        // Saves the position, then the player goes to its control thread
        // (`Player::drop` sends Stop; nothing is set to Null from here).
        // Dropping the view also stops its scrub-preview worker.
        self.close_view();
        // No thumbnail is read from the queue or written after this; the
        // root waits for `workers_finished` before it goes on.
        self.thumbs.shutdown();
    }

    fn jobs_finished(&self) -> bool {
        self.jobs.load(std::sync::atomic::Ordering::SeqCst) == 0
    }

    fn workers_finished(&self) -> bool {
        self.workers.quiesced()
    }

    fn idle_due(&mut self, now: Instant) -> bool {
        if self.opener.key.is_none() {
            return false;
        }
        let playing = matches!(
            &self.view,
            View::Player(pv) if pv.player.state() == PlayState::Playing
        );
        let minutes = self.cfg.autolock_minutes();
        self.autolock.due(now, minutes, playing)
    }

    fn touch(&mut self, now: Instant) {
        self.autolock.touch(now);
    }

    fn idle_deadline(&self, now: Instant) -> Option<Instant> {
        self.opener.key.as_ref()?;
        self.autolock
            .remaining(now, self.cfg.autolock_minutes())
            .map(|left| now + left)
    }

    fn take_lock_request(&mut self) -> bool {
        std::mem::take(&mut self.lock_requested)
    }

    fn take_convert_request(&mut self) -> Option<crate::root::ConvertRequest> {
        self.convert_request.take()
    }

    fn keys(&self) -> Option<crate::root::Keep> {
        Some((self.opener.key.clone()?, self.thumb_keys.clone()?))
    }

    fn conversion_finished(
        &mut self,
        kind: crate::root::ConvertKind,
        outcome: crate::root::ConvertOutcome,
    ) {
        use crate::root::ConvertOutcome as O;
        let k = if outcome == O::Done {
            ToastKind::Info
        } else {
            ToastKind::Error
        };
        self.toast(k, vault_ui::finished_text(kind, outcome));
        // A new window, a fresh idle clock.
        self.autolock = vault_ui::AutoLock::new(Instant::now());
    }
}

/// A `--screenshot` request. egui answers a screenshot request through a
/// callback; it hands the image to the frame loop over a channel.
pub(crate) struct ScreenshotRequest {
    rx: Receiver<Arc<egui::ColorImage>>,
}

impl ScreenshotRequest {
    /// Ask for a screenshot of the next frame.
    pub(crate) fn send(ctx: &egui::Context) -> Self {
        let (tx, rx) = channel();
        let repaint = ctx.clone();
        ctx.request_screenshot(move |image| {
            // The receiver only goes away with the window: nobody left to tell.
            let _ = tx.send(image);
            repaint.request_repaint();
        });
        Self { rx }
    }

    /// The image, once it has arrived.
    pub(crate) fn take(&self) -> Option<Arc<egui::ColorImage>> {
        self.rx.try_recv().ok()
    }
}

/// Save a screenshot's image as a PNG (`--screenshot`).
pub(crate) fn write_screenshot(img: &egui::ColorImage, path: &std::path::Path) {
    let [w, h] = img.resolution();
    let mut raw = Vec::with_capacity(w * h * 4);
    for p in img.pixels() {
        raw.extend_from_slice(&[p.r(), p.g(), p.b(), 255]);
    }
    match image::RgbaImage::from_raw(w as u32, h as u32, raw).map(|i| i.save(path)) {
        Some(Ok(())) => eprintln!("screenshot written"),
        _ => eprintln!("screenshot failed"),
    }
}

pub(crate) fn window_icon(bytes: &[u8]) -> Arc<egui::IconData> {
    let img = image::load_from_memory(bytes)
        .expect("bundled icon decodes")
        .to_rgba8();
    Arc::new(egui::IconData {
        width: img.width(),
        height: img.height(),
        rgba: img.into_raw(),
    })
}

fn load_icon(ctx: &egui::Context, name: &str, bytes: &[u8]) -> TextureHandle {
    let img = image::load_from_memory(bytes)
        .expect("bundled icon decodes")
        .to_rgba8();
    let size = [img.width() as usize, img.height() as usize];
    ctx.load_texture(
        name,
        egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw()),
        egui::TextureOptions::LINEAR,
    )
}

impl JizzApp {
    /// Interface language: `--lang`, then the saved choice, then the system
    /// locale, then English. Also needed by the lock screen.
    pub(crate) fn apply_language(opts: &Options, cfg: Option<&Config>) {
        let saved = cfg.map_or_else(|| Config::load().language, |c| c.language.clone());
        let lang = opts
            .lang
            .as_deref()
            .and_then(crate::i18n::Lang::parse)
            .or_else(|| saved.as_deref().and_then(crate::i18n::Lang::parse))
            .or_else(crate::i18n::from_env)
            .unwrap_or(crate::i18n::Lang::En);
        crate::i18n::set(lang);
    }

    /// Build the app around an opened library. Nothing runs against the
    /// library before this point: a locked vault has no quick check, no cache
    /// prune and no doctor until its key opened it.
    pub(crate) fn open(
        ctx: &egui::Context,
        render_state: Option<egui_wgpu::RenderState>,
        opts: Options,
        lib: Library,
    ) -> Result<Self, String> {
        theme::apply(ctx);
        let Library {
            db,
            read_only,
            opener,
            thumb_keys,
        } = lib;
        let (tx, rx) = channel();
        let persist_cfg = opts.config.is_none();
        if persist_cfg && opts.bench.is_none() && opts.screenshot.is_none() {
            // One quiet look at the codecs, off the UI thread.
            let (tx, ctx) = (tx.clone(), ctx.clone());
            std::thread::spawn(move || {
                let r = jizzcraft_media::doctor::run();
                if r.exit_code() != 0 {
                    let _ = tx.send(JobMsg::Codecs);
                    ctx.request_repaint();
                }
            });
        }
        let mut cfg = opts.config.clone().unwrap_or_else(Config::load);
        let jobs = Arc::new(std::sync::atomic::AtomicU32::new(0));
        if persist_cfg && opts.bench.is_none() && opts.screenshot.is_none() {
            // Quiet start-up upkeep, off the UI thread: one integrity check,
            // and the cache trimmed at most once a day.
            let (tx, ctx, opener2) = (tx.clone(), ctx.clone(), opener.clone());
            let ticket = JobTicket::new(&jobs);
            std::thread::spawn(move || {
                let _ticket = ticket;
                // On a failed check, copy the library aside (same mechanism
                // as the pre-remove backup) and say so only if it worked.
                let kept = opener2.open_read_only().ok().and_then(|d| {
                    d.quick_check().is_err().then(|| {
                        d.backup_tagged("pre-check")
                            .map(|b| b.is_some())
                            .unwrap_or(false)
                    })
                });
                if let Some(backup_kept) = kept {
                    let _ = tx.send(JobMsg::DbProblem { backup_kept });
                    ctx.request_repaint();
                }
            });
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            if cache_prune_due(cfg.cache_pruned_at, now) {
                cfg.cache_pruned_at = Some(now);
                cfg.save();
                std::thread::spawn(|| {
                    jizzcraft_media::thumbs::prune_cache(CACHE_MAX_BYTES);
                });
            }
        }
        Self::apply_language(&opts, Some(&cfg));
        if opts.disguised {
            // Start neutral: discreet mode on, even if the saved config says off.
            cfg.discreet = true;
        }

        let mut registry = Registry::new();
        register_core::<JizzApp>(&mut registry);
        register_ui_commands(&mut registry);
        tools::register_tool_commands(&mut registry);
        move_folder::register(&mut registry);
        thumb_frame::register(&mut registry);
        interop::register(&mut registry);
        duplicates::register(&mut registry);
        settings::register(&mut registry);
        vault_ui::register(&mut registry);
        #[cfg(feature = "network")]
        {
            downloads::register(&mut registry);
            web_pages::register(&mut registry);
            browser::register(&mut registry);
            status_chip::register(&mut registry);
        }

        let workers = jizzcraft_media::service::Workers::new();
        let (script_tx, script_rx) = std::sync::mpsc::channel();
        let mut app = JizzApp {
            ctx: ctx.clone(),
            db,
            read_only,
            opener,
            thumb_keys: thumb_keys.clone(),
            jobs,
            lock_cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            lock_requested: false,
            convert_request: None,
            vault_ui: vault_ui::VaultUi::default(),
            autolock: vault_ui::AutoLock::new(Instant::now()),
            registry: Rc::new(registry),
            cfg,
            persist_cfg,
            view: View::Library,
            view_token: 0,
            render_state,
            bench: None,
            tab: opts
                .tab
                .as_deref()
                .and_then(Tab::parse)
                .unwrap_or(Tab::Library),
            search: String::new(),
            selected: None,
            selected_index: None,
            sort: SortKey::default(),
            sort_desc: false,
            last_cols: 1,
            scroll_to: None,
            grid_scroll: (0.0, 0.0),
            focus_search: false,
            marker_cache: None,
            info_cache: None,
            studio_cache: None,
            info_ui: meta_ui::InfoUi::default(),
            alias_edit: None,
            autoplay_at: None,
            script_counts: HashMap::new(),
            script_tx,
            script_rx,
            extra: None,
            view_label: String::new(),
            seed: 1,
            slideshow: Slideshow {
                interval: 5,
                ..Default::default()
            },
            triage: None,
            save_view: None,
            remove_folder: None,
            move_folder: None,
            remove_cancel: None,
            sidebar: None,
            org: organize::OrgState::default(),
            tree_expanded: HashSet::new(),
            stats: Stats::default(),
            total: 0,
            generation: 1,
            page: Page::default(),
            tx,
            rx,
            busy: 0,
            toasts: Vec::new(),
            show_docs: false,
            pending_minimize: false,
            #[cfg(feature = "network")]
            downloads: downloads::Downloads::new(opts.disguised),
            settings: settings::Settings::default(),
            interop: interop::InteropUi::default(),
            dup: duplicates::DupUi::default(),
            #[cfg(feature = "network")]
            web_pages: web_pages::WebPages::default(),
            #[cfg(feature = "network")]
            send_cards: send_card::SendCards::default(),
            #[cfg(feature = "network")]
            browser: browser::Browser::default(),
            #[cfg(feature = "network")]
            proxy_test: status_chip::ProxyTest::default(),
            queue: Vec::new(),
            thumbs: {
                let ctx = ctx.clone();
                ThumbService::tracked(
                    paths::cache_dir(),
                    thumb_keys,
                    Arc::new(move || ctx.request_repaint()),
                    &workers,
                )
            },
            workers,
            textures: HashMap::new(),
            thumb_failed: HashSet::new(),
            meta_tried: HashSet::new(),
            icon_peach: window_icon(PEACH_PNG),
            icon_viewer: window_icon(VIEWER_PNG),
            peach: load_icon(ctx, "peach", PEACH_PNG),
            viewer_icon: load_icon(ctx, "viewer", VIEWER_PNG),
            last_title: String::new(),
            frame_no: 0,
            screenshot: None,
            idle_frames: 0,
            opts,
        };
        app.sort = app
            .cfg
            .sort
            .as_deref()
            .and_then(SortKey::parse)
            .unwrap_or_default();
        app.sort_desc = app.cfg.sort_desc;
        if !app.persist_cfg {
            // Scripted runs (bench, screenshot, supplied config) skip the
            // first-run tour; nothing is saved either way.
            app.cfg.onboarding_done = true;
        }
        app.refresh();
        if let Some((file, secs)) = app.opts.bench.clone() {
            let name = file
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            app.open_player(None, name, &file, None);
            app.bench = Some(BenchState::new(file, secs));
        } else if let Some(dir) = app.opts.import.clone() {
            app.start_scan(Some(dir));
        } else {
            if let Some(idx) = app.opts.open_index {
                app.open_index(idx);
            }
            for (name, args) in std::mem::take(&mut app.opts.commands) {
                // The browser starts from a click or its key, never at launch.
                if name == "browser.open" {
                    continue;
                }
                app.queue.push((name, args));
            }
        }
        Ok(app)
    }

    // ---- state -----------------------------------------------------------

    fn filter(&self) -> Filter {
        if let Some(extra) = &self.extra {
            let mut f = extra.clone();
            if !self.search.trim().is_empty() {
                f.name = Some(self.search.clone());
            }
            f.include_missing = true;
            f.seed = self.seed;
            f.limit = None;
            f.offset = 0;
            return f;
        }
        Filter {
            seed: self.seed,
            kind: match self.tab {
                Tab::Images => Some(MediaKind::Image),
                Tab::Videos => Some(MediaKind::Video),
                _ => None,
            },
            favorites: self.tab == Tab::Favorites,
            name: Some(self.search.clone()).filter(|s| !s.trim().is_empty()),
            include_missing: true,
            sort: self.sort,
            desc: self.sort_desc,
            ..Default::default()
        }
    }

    /// Invalidate cached counts and page after any change to the library or filter.
    fn refresh(&mut self) {
        self.generation += 1;
        self.stats = self.db.stats().unwrap_or_default();
        self.total = self.db.count(&self.filter()).unwrap_or(0);
    }

    fn ensure_page(&mut self, start: u64, end: u64) {
        let have = self.page.generation == self.generation
            && start >= self.page.offset
            && end <= self.page.offset + self.page.items.len() as u64;
        if have {
            return;
        }
        let pad = 24;
        let offset = start.saturating_sub(pad);
        let limit = (end - start) + pad * 2;
        let f = Filter {
            limit: Some(limit),
            offset,
            ..self.filter()
        };
        self.page = Page {
            generation: self.generation,
            offset,
            items: self.db.query(&f).unwrap_or_default(),
        };
    }

    fn selected_media(&self) -> Option<Media> {
        let id = self.selected?;
        self.db.get(id).ok().flatten()
    }

    /// Slim strip shown while triaging: progress, then one button per
    /// decision, each labelled with its key from `keys.rs`.
    fn triage_strip(&mut self, ctx: &egui::Context) {
        let Some(t) = &self.triage else { return };
        if matches!(self.view, View::Library) {
            return;
        }
        let text = format!(
            "TRIAGE · {} OF {}",
            (t.done as u64 + 1).min(t.start_total.max(1)),
            t.start_total
        );
        let lh = self.cfg.left_hand;
        let mut clicked = None;
        egui::Area::new(egui::Id::unique("triage-strip"))
            .anchor(Align2::CENTER_TOP, vec2(0.0, 104.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(BG.gamma_multiply(0.9))
                    .stroke(Stroke::new(1.0, LINE_STRONG))
                    .inner_margin(egui::Margin::symmetric(12, 6))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(theme::hud(&text, TEXT));
                            for (label, cmd) in TRIAGE_BUTTONS {
                                ui.add_space(8.0);
                                let bind = keys::button_hint(keys::Ctx::Triage, lh, cmd, "{}");
                                let label = crate::i18n::tr(label);
                                let shown = match bind {
                                    Some(b) => format!("{label} {}", b.keys),
                                    None => label.to_owned(),
                                };
                                let mut r = widgets::toggle_chip(ui, &shown, false);
                                if let Some(b) = bind {
                                    r = r.on_hover_text(crate::i18n::tr(b.doc));
                                }
                                if r.clicked() {
                                    clicked = Some(cmd);
                                }
                            }
                        });
                    });
            });
        if let Some(cmd) = clicked {
            self.push(cmd, json!({}));
        }
    }

    /// A chip for a command that also has a key in `ctx`: its hint gives the
    /// shortcut's description and key, or `doc` when that context has none.
    #[allow(clippy::too_many_arguments)]
    fn command_chip(
        &mut self,
        ui: &mut Ui,
        label: &'static str,
        on: bool,
        ctx: keys::Ctx,
        cmd: &'static str,
        args: &'static str,
        doc: &'static str,
    ) {
        let hint = match keys::button_hint(ctx, self.cfg.left_hand, cmd, args) {
            Some(b) => format!("{} · {}", crate::i18n::tr(b.doc), b.keys),
            None => crate::i18n::tr(doc).to_owned(),
        };
        if widgets::toggle_chip(ui, crate::i18n::tr(label), on)
            .on_hover_text(hint)
            .clicked()
        {
            self.push(
                cmd,
                serde_json::from_str(args).unwrap_or_else(|_| json!({})),
            );
        }
    }

    /// Buttons for random pick, slideshow and triage, which used to be keys
    /// only (the Library menu has them too, for narrow windows). Hidden while
    /// triaging: the strip has its own buttons there.
    fn reach_chips(&mut self, ui: &mut Ui, wide: bool) {
        if self.triage.is_some() {
            return;
        }
        let active = self.slideshow.active;
        match &self.view {
            View::Library if !wide => {}
            View::Library => {
                // Right to left: this reads "Random · Slideshow · Triage".
                for (label, cmd, args, doc) in LIBRARY_BUTTONS {
                    let on = cmd == "view.slideshow" && active;
                    self.command_chip(ui, label, on, keys::Ctx::Library, cmd, args, doc);
                }
            }
            View::Image(_) | View::Player(_) => {
                let ctx = if matches!(self.view, View::Image(_)) {
                    keys::Ctx::Viewer
                } else {
                    keys::Ctx::Player
                };
                if active {
                    let pause = if self.slideshow.paused {
                        "Resume"
                    } else {
                        "Pause"
                    };
                    // Right to left: "Slideshow · Pause".
                    let [(scmd, sargs, sdoc), (pcmd, pargs, pdoc)] = SLIDESHOW_BUTTONS;
                    self.command_chip(ui, pause, false, ctx, pcmd, pargs, pdoc);
                    self.command_chip(ui, "Slideshow", true, ctx, scmd, sargs, sdoc);
                } else if wide && ctx == keys::Ctx::Viewer {
                    let (label, cmd, args, doc) = LIBRARY_BUTTONS[2];
                    self.command_chip(ui, label, false, ctx, cmd, args, doc);
                }
            }
        }
    }

    fn current_index(&self) -> Option<u64> {
        match &self.view {
            View::Image(iv) => Some(iv.index),
            View::Player(pv) => pv.index,
            View::Library => None,
        }
    }

    /// Apply one triage decision to the open item and move on.
    fn triage_act(&mut self, favorite: Option<bool>, hidden: Option<bool>) {
        let (Some(id), Some(idx)) = (self.selected, self.current_index()) else {
            return;
        };
        let Some(m) = self.db.get(id).ok().flatten() else {
            return;
        };
        let patch = jizzcraft_core::MediaPatch {
            favorite,
            hidden,
            inbox: Some(false),
            ..Default::default()
        };
        if self.db.patch(id, &patch).is_err() {
            return;
        }
        if let Some(t) = &mut self.triage {
            t.undo.push((id, idx, m.favorite, m.hidden, m.inbox));
            t.done += 1;
        }
        self.refresh();
        self.triage_show(idx);
    }

    /// Open the item now at `idx`, or finish when the inbox is empty.
    fn triage_show(&mut self, idx: u64) {
        if self.total == 0 {
            let done = self.triage.as_ref().map_or(0, |t| t.done);
            self.triage = None;
            self.close_view();
            let base = crate::i18n::tr_dyn(&format!("Inbox zero · {done} triaged")).into_owned();
            let text = match crate::fun::quip(crate::fun::Quip::InboxZero) {
                Some(q) => format!("{base} · {q}"),
                None => base,
            };
            self.toast(ToastKind::Info, text);
            return;
        }
        self.open_index(idx.min(self.total - 1));
    }

    /// Autoplay-next: when a video ends, count down three seconds, then step.
    /// Missing items are skipped, and the list wraps when looping is on.
    fn tick_autoplay(&mut self, ctx: &egui::Context) {
        let (cur, ended, looping) = match &self.view {
            View::Player(pv) => (
                pv.index,
                pv.player.state() == PlayState::Ended,
                pv.player.loop_points() != (None, None),
            ),
            _ => {
                self.autoplay_at = None;
                return;
            }
        };
        let want = ended && self.cfg.autoplay_next && !looping;
        let next = match cur {
            Some(c) if want => self.next_playable(c, 1),
            _ => None,
        };
        let Some(pv) = (match &mut self.view {
            View::Player(pv) => Some(pv),
            _ => None,
        }) else {
            return;
        };
        if let Some(next) = next {
            let at = *self
                .autoplay_at
                .get_or_insert_with(|| Instant::now() + Duration::from_secs(3));
            let left = at.saturating_duration_since(Instant::now());
            pv.autoplay_in = Some(left.as_secs() as u32 + 1);
            if left.is_zero() {
                self.autoplay_at = None;
                self.open_index(next);
            } else {
                ctx.request_repaint_after(Duration::from_millis(250));
            }
        } else {
            pv.autoplay_in = None;
            self.autoplay_at = None;
        }
    }

    /// Markers of one item, cached per library generation.
    fn markers_of(&mut self, id: i64) -> Vec<jizzcraft_core::Marker> {
        if let Some((cid, gen_, v)) = &self.marker_cache
            && *cid == id
            && *gen_ == self.generation
        {
            return v.clone();
        }
        let v = self.db.markers(id).unwrap_or_default();
        self.marker_cache = Some((id, self.generation, v.clone()));
        v
    }

    /// The item a user-data command applies to: explicit id, else the open
    /// video, else the selection.
    fn target_id(&self, args: &Value) -> Option<i64> {
        args.get("id").and_then(Value::as_i64).or(match &self.view {
            View::Player(pv) => pv.media_id.or(self.selected),
            _ => self.selected,
        })
    }

    /// Select the item at `idx` and scroll it into view.
    fn select_index(&mut self, idx: u64) {
        if self.total == 0 {
            return;
        }
        let idx = idx.min(self.total - 1);
        self.ensure_page(idx, idx + 1);
        if let Some(m) = self.page.items.get((idx - self.page.offset) as usize) {
            self.selected = Some(m.id);
            self.selected_index = Some(idx);
            self.scroll_to = Some(idx);
        }
    }

    pub fn toast(&mut self, kind: ToastKind, text: impl Into<String>) {
        self.toasts.push(Toast {
            text: text.into(),
            kind,
            until: Instant::now() + Duration::from_secs(5),
        });
    }

    fn discreet(&self) -> bool {
        self.cfg.discreet
    }

    /// Apply the saved zoom and motion preference; egui's Ctrl+= / Ctrl+- /
    /// Ctrl+0 change the zoom factor, which is clamped and saved here.
    fn sync_appearance(&mut self, ctx: &egui::Context) {
        if self.frame_no == 1 {
            ctx.set_zoom_factor(theme::clamp_zoom(self.cfg.ui_zoom.unwrap_or(1.0)));
            theme::set_reduce_motion(ctx, self.cfg.reduce_motion);
        }
        let cur = ctx.zoom_factor();
        let ok = theme::clamp_zoom(cur);
        if (ok - cur).abs() > f32::EPSILON {
            ctx.set_zoom_factor(ok);
        }
        let saved = self.cfg.ui_zoom.unwrap_or(1.0);
        if (ok - saved).abs() > 0.001 {
            self.cfg.ui_zoom = Some(ok);
            self.save_cfg();
        }
    }

    fn save_cfg(&self) {
        if self.persist_cfg {
            self.cfg.save();
        }
    }

    // ---- commands --------------------------------------------------------

    pub fn run(&mut self, name: &str, args: Value) {
        let reg = Rc::clone(&self.registry);
        match reg.run(self, name, args) {
            Ok(_) => {
                if meta_ui::changes_metadata(name) {
                    self.refresh();
                }
            }
            Err(e) => {
                jizzcraft_core::debug_log!("command {name} failed: {e}");
                self.toast(ToastKind::Error, e.to_string());
            }
        }
    }

    /// Open the item at `index` of the current list: images in the viewer.
    fn open_index(&mut self, index: u64) {
        if index >= self.total {
            return;
        }
        self.ensure_page(index, index + 1);
        let Some(m) = self
            .page
            .items
            .get((index - self.page.offset) as usize)
            .cloned()
        else {
            return;
        };
        self.selected = Some(m.id);
        if m.missing {
            self.toast(ToastKind::Error, crate::i18n::tr("File is missing on disk"));
            return;
        }
        match m.kind {
            MediaKind::Image => {
                self.view_token += 1;
                let token = self.view_token;
                self.view = View::Image(Box::new(ImageView {
                    index,
                    name: m.name.clone(),
                    token,
                    tex: None,
                    size: [0, 0],
                    error: None,
                    zoom: Zoom::Fit,
                    pan: egui::Vec2::ZERO,
                }));
                let tx = self.tx.clone();
                let ctx = self.ctx.clone();
                let path = m.path.clone();
                std::thread::spawn(move || {
                    let result = decode_for_view(&path);
                    let _ = tx.send(JobMsg::Image { token, result });
                    ctx.request_repaint();
                });
            }
            MediaKind::Video => {
                if m.duration_ms.is_none() {
                    let (tx, ctx, path, id) =
                        (self.tx.clone(), self.ctx.clone(), m.path.clone(), m.id);
                    std::thread::spawn(move || {
                        if let Ok(meta) = jizzcraft_media::probe::probe(&path) {
                            let _ = tx.send(JobMsg::Meta(id, meta));
                            ctx.request_repaint();
                        }
                    });
                }
                let name = m.name.clone();
                self.open_player(Some(index), name, &m.path, Some(&m));
            }
        }
    }

    /// Open an item outside the current list (a duplicate group, say).
    fn open_by_id(&mut self, id: i64) {
        let Ok(Some(m)) = self.db.get(id) else {
            return;
        };
        self.selected = Some(m.id);
        if m.missing {
            self.toast(ToastKind::Error, crate::i18n::tr("File is missing on disk"));
            return;
        }
        if m.kind == MediaKind::Video {
            let name = m.name.clone();
            self.open_player(None, name, &m.path, Some(&m));
        }
    }

    /// Forget every stream that is still opening, so it cannot take over the
    /// window (or start playing audio) after a panic or boss key.
    fn cancel_pending_streams(&mut self) {
        #[cfg(feature = "network")]
        {
            self.downloads.cancel_pending();
            self.send_cards.cancel_pending();
            self.browser.stop();
        }
    }

    /// Boss key: pause, mute, discreet mode, leave fullscreen, minimize.
    /// Also known as "I was reading the documentation".
    fn boss_key(&mut self) {
        self.cancel_pending_streams();
        self.org_panic();
        self.cfg.discreet = true;
        self.autoplay_at = None;
        self.slideshow.active = false;
        self.save_cfg();
        // A stream (no library row) is closed outright: dropping the reader
        // cancels every request still in flight.
        if matches!(&self.view, View::Player(pv) if pv.media_id.is_none() && pv.index.is_none()) {
            self.close_view();
        }
        let mut was_fullscreen = false;
        if let View::Player(pv) = &mut self.view {
            pv.player.pause();
            pv.player.set_muted(true);
            if pv.fullscreen {
                pv.fullscreen = false;
                was_fullscreen = true;
                self.ctx
                    .send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
            }
        }
        if was_fullscreen {
            self.pending_minimize = true;
            self.ctx.request_repaint();
        } else {
            self.ctx
                .send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        }
        // Optional: the boss key also locks an encrypted library (the same
        // path as the menu and the inactivity timer).
        if self.cfg.boss_locks {
            self.lock_vault();
        }
    }

    fn open_player(
        &mut self,
        index: Option<u64>,
        name: String,
        path: &std::path::Path,
        media: Option<&Media>,
    ) {
        self.close_view();
        let ctx = self.ctx.clone();
        let vol = f64::from(self.cfg.volume.unwrap_or(0.8));
        // egui turns every zero-delay `request_repaint()` into two repaints;
        // a 1 ms delay gives exactly one pass per decoded frame.
        let wake = Arc::new(move || ctx.request_repaint_after(Duration::from_millis(1)));
        let player = Player::open(path, vol, wake);
        let mut pv = PlayerView::new(index, name, player);
        if let Some(m) = media {
            pv.media_id = Some(m.id);
            pv.duration_hint = m.duration_ms;
            pv.source = Some((m.path.clone(), m.size, m.mtime));
            pv.thumb_keys = self.thumb_keys.clone();
            pv.workers = self.workers.clone();
            // Offer to continue where it stopped, unless resume is switched off.
            if let Some(ms) = m.resume_ms
                && ms >= 5_000
                && self.db.resume_enabled()
            {
                let at = Duration::from_millis(ms);
                pv.player.seek(at, true);
                pv.resumed = Some((at, Instant::now()));
            }
        }
        {
            let ctx = self.ctx.clone();
            pv.subs = crate::subs::spawn_for(path, self.cfg.subs.clone(), move || {
                ctx.request_repaint();
            });
        }
        {
            let ctx = self.ctx.clone();
            pv.heat = crate::subs::Heat::spawn(path.to_path_buf(), move || ctx.request_repaint());
        }
        pv.autoplay_on = self.cfg.autoplay_next;
        pv.previews_enabled = !self.cfg.no_previews;
        self.view = View::Player(Box::new(pv));
        self.autoplay_at = None;
    }

    /// Persist playback progress (resume point, play count) for the open video.
    fn flush_progress(&mut self) {
        let View::Player(pv) = &mut self.view else {
            return;
        };
        let Some(id) = pv.media_id else { return };
        let state = pv.player.state();
        if matches!(state, PlayState::Loading | PlayState::Error) {
            return;
        }
        let dur = pv
            .player
            .duration()
            .map(|d| d.as_millis() as u64)
            .or(pv.duration_hint);
        let mut pos = pv.player.position().as_millis() as u64;
        if state == PlayState::Ended {
            pos = dur.unwrap_or(pos);
        }
        // A play counts once 10 s (or 20 % of a short clip) has been watched.
        let threshold = dur.map_or(10_000, |d| (d / 5).min(10_000));
        let count = !pv.counted && pos >= threshold;
        if let Ok(p) = self.db.record_progress(id, pos, dur, count)
            && p.counted
        {
            pv.counted = true;
        }
        pv.last_write = Instant::now();
        self.generation += 1;
    }

    /// Leave the current view, freeing its GPU resources. Dropping a `Player`
    /// only sends a message: pipeline teardown happens on its own thread.
    fn close_view(&mut self) {
        self.flush_progress();
        if let View::Player(pv) = &mut self.view {
            pv.release(self.render_state.as_ref());
            if pv.fullscreen {
                self.ctx
                    .send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
            }
        }
        self.view = View::Library;
    }

    fn step_view(&mut self, delta: i64) {
        let cur = match &self.view {
            View::Image(iv) => Some(iv.index),
            View::Player(pv) => pv.index,
            View::Library => None,
        };
        let Some(cur) = cur else { return };
        let next = cur as i64 + delta;
        if next >= 0 && (next as u64) < self.total {
            self.open_index(next as u64);
        }
    }

    /// End of a folder-removal job: reset the view, one toast, counts only.
    fn finish_remove(
        &mut self,
        root: &std::path::Path,
        result: Result<jizzcraft_core::RemoveReport, String>,
    ) {
        match result {
            Ok(r) => {
                // A view that pointed inside the removed root would now be empty.
                if self
                    .extra
                    .as_ref()
                    .and_then(|f| f.dir.as_ref())
                    .is_some_and(|d| d.starts_with(root))
                {
                    self.extra = None;
                    self.view_label.clear();
                }
                self.selected = None;
                self.selected_index = None;
                self.refresh();
                let n = r.removed.to_string();
                let text = if r.cancelled {
                    crate::i18n::trf(
                        "Folder removal cancelled after {} items. A backup was kept.",
                        &[&n],
                    )
                } else {
                    crate::i18n::trf(
                        "Folder removed from the library: {} items. Files on disk were not deleted.",
                        &[&n],
                    )
                };
                self.toast(ToastKind::Info, text);
            }
            Err(_) => {
                self.refresh();
                self.toast(
                    ToastKind::Error,
                    crate::i18n::tr("Removing the folder failed. Files on disk were not touched."),
                );
            }
        }
    }

    fn start_scan(&mut self, dir: Option<PathBuf>) {
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        let opener = self.opener.clone();
        let ticket = JobTicket::new(&self.jobs);
        let ctl = jizzcraft_core::scan::ScanControl {
            cancel: self.lock_cancel.clone(),
            ..Default::default()
        };
        self.busy += 1;
        std::thread::spawn(move || {
            let _ticket = ticket;
            let result = (|| {
                let mut db = opener.open().map_err(|e| e.to_string())?;
                match dir {
                    Some(d) => jizzcraft_core::scan::import_folder_with(&mut db, &d, &ctl)
                        .map_err(|e| e.to_string()),
                    None => jizzcraft_core::scan::rescan_all_with(&mut db, &ctl)
                        .map(|r| (0, r))
                        .map_err(|e| e.to_string()),
                }
            })();
            let _ = tx.send(JobMsg::Scan(result));
            ctx.request_repaint();
        });
    }

    fn pick_folder(&mut self) {
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let folder = rfd::FileDialog::new()
                .set_title(crate::i18n::tr("Add folder"))
                .pick_folder();
            let _ = tx.send(JobMsg::Folder(folder));
            ctx.request_repaint();
        });
    }

    fn poll_jobs(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                JobMsg::Folder(Some(dir)) => self.start_scan(Some(dir)),
                JobMsg::Folder(None) => {}
                JobMsg::InteropFolder(f) => self.interop_folder_chosen(f),
                JobMsg::MovePicked { from, name, to } => self.move_folder_picked(from, name, to),
                JobMsg::MoveCounted {
                    from,
                    to,
                    name,
                    result,
                } => self.move_folder_counted(from, to, name, result),
                JobMsg::OrgExport(id, dest) => self.org_export_to(id, dest),
                JobMsg::Codecs => self.toast(
                    ToastKind::Info,
                    "Some codecs are missing: run `jizzcraft --doctor` for the fix.",
                ),
                JobMsg::Meta(id, meta) => {
                    if self.db.set_meta(id, &meta).is_ok() {
                        self.generation += 1;
                    }
                }
                JobMsg::Image { token, result } => {
                    if let View::Image(iv) = &mut self.view
                        && iv.token == token
                    {
                        match result {
                            Ok(img) => {
                                let [w, h] = img.resolution();
                                iv.size = [w as u32, h as u32];
                                let opts = egui::TextureOptions {
                                    magnification: egui::TextureFilter::Nearest,
                                    minification: egui::TextureFilter::Linear,
                                    ..Default::default()
                                };
                                iv.tex = Some(self.ctx.load_texture("viewer-image", img, opts));
                            }
                            Err(e) => iv.error = Some(e),
                        }
                    }
                }
                JobMsg::DbProblem { backup_kept } => self.toast(
                    ToastKind::Error,
                    if backup_kept {
                        crate::i18n::tr(
                            "The library database reported a problem. A backup was kept.",
                        )
                    } else {
                        crate::i18n::tr(
                            "The library database reported a problem. No backup could be made.",
                        )
                    },
                ),
                JobMsg::Removed { root, result } => {
                    self.busy = self.busy.saturating_sub(1);
                    self.remove_cancel = None;
                    self.finish_remove(&root, result);
                }
                JobMsg::Done { label, result } => {
                    self.busy = self.busy.saturating_sub(1);
                    match result {
                        Ok(t) => {
                            let (l, t) = (crate::i18n::tr_dyn(label), crate::i18n::tr_dyn(&t));
                            self.toast(ToastKind::Info, format!("{l}: {t}"))
                        }
                        Err(e) if e == "cancelled" => {}
                        Err(e) => {
                            let l = crate::i18n::tr_dyn(label);
                            self.toast(
                                ToastKind::Error,
                                format!("{l} {}: {e}", crate::i18n::tr("failed")),
                            )
                        }
                    }
                    self.refresh();
                }
                JobMsg::Scan(res) => {
                    self.busy = self.busy.saturating_sub(1);
                    match res {
                        Ok((_, r)) => {
                            let mut text = format!("{} added · {} unchanged", r.added, r.unchanged);
                            if r.marked_missing > 0 {
                                text += &format!(" · {} missing", r.marked_missing);
                            }
                            if r.errors > 0 {
                                text += &format!(" · {} unreadable", r.errors);
                            }
                            let kind = if r.errors > 0 {
                                ToastKind::Error
                            } else {
                                ToastKind::Info
                            };
                            let mut text = crate::i18n::tr_dyn(&text).into_owned();
                            if r.added > 0
                                && r.errors == 0
                                && let Some(q) = crate::fun::quip(crate::fun::Quip::Scanned)
                            {
                                text = format!("{text} · {q}");
                            }
                            self.toast(kind, text);
                            self.refresh();
                            if let Some(idx) = self.opts.open_index.take() {
                                self.open_index(idx);
                            }
                            for (name, args) in std::mem::take(&mut self.opts.commands) {
                                self.queue.push((name, args));
                            }
                        }
                        Err(e) => self.toast(ToastKind::Error, format!("Import failed: {e}")),
                    }
                }
            }
        }
    }

    /// Upload finished thumbnails (bounded per frame) and store probed metadata.
    fn poll_thumbs(&mut self, ctx: &egui::Context) {
        let mut meta_changed = false;
        for _ in 0..8 {
            let Some(done) = self.thumbs.try_recv() else {
                break;
            };
            if let Some(meta) = &done.meta
                && self.db.set_meta(done.id, meta).is_ok()
            {
                meta_changed = true;
            }
            match done.thumb {
                Ok(t) => {
                    let tex = upload_thumb(ctx, done.id, &t, self.frame_no);
                    self.textures.insert(done.id, tex);
                }
                Err(_) => {
                    self.thumb_failed.insert(done.id);
                }
            }
        }
        if meta_changed {
            self.generation += 1;
        }
        if self.textures.len() > MAX_TEXTURES {
            let mut by_age: Vec<(u64, i64)> =
                self.textures.iter().map(|(id, t)| (t.used, *id)).collect();
            by_age.sort_unstable();
            for (_, id) in by_age
                .into_iter()
                .take(self.textures.len() - MAX_TEXTURES + 32)
            {
                self.textures.remove(&id);
            }
        }
        if self.thumbs.is_busy() {
            ctx.request_repaint_after(Duration::from_millis(60));
        }
    }

    fn drain_queue(&mut self) {
        for (name, args) in std::mem::take(&mut self.queue) {
            self.run(&name, args);
        }
    }

    fn push(&mut self, name: &str, args: Value) {
        self.queue.push((name.to_owned(), args));
    }

    // ---- frame -----------------------------------------------------------

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        let events = ctx.input(|i| i.events.clone());
        if events.is_empty() {
            return;
        }
        // While a text field has focus only Ctrl-chords go through.
        let typing = ctx.egui_wants_keyboard_input();
        let kctx = match &self.view {
            View::Library => keys::Ctx::Library,
            _ if self.triage.is_some() => keys::Ctx::Triage,
            View::Image(_) => keys::Ctx::Viewer,
            View::Player(_) => keys::Ctx::Player,
        };
        let lh = self.cfg.left_hand;
        for ev in &events {
            if let Some(bind) =
                keys::active(kctx, lh).find(|b| (b.ctrl || !typing) && keys::hit(ev, b))
            {
                let args = serde_json::from_str(bind.args).unwrap_or_else(|_| json!({}));
                self.push(bind.cmd, args);
            }
        }
    }

    fn update_title(&mut self, ctx: &egui::Context) {
        let title = if self.discreet() || self.opts.disguised {
            "Viewer"
        } else {
            "JizzCraft"
        };
        if self.last_title != title {
            let icon = if self.discreet() || self.opts.disguised {
                &self.icon_viewer
            } else {
                &self.icon_peach
            };
            ctx.send_viewport_cmd(egui::ViewportCommand::Icon(Some(icon.clone())));
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.into()));
            self.last_title = title.into();
        }
    }

    fn drive_bench(&mut self, ctx: &egui::Context, t0: Instant) {
        let Some(b) = &mut self.bench else { return };
        let View::Player(pv) = &self.view else { return };
        ctx.request_repaint_after(Duration::from_millis(250));
        if let Some(last) = b.last_start.replace(t0)
            && b.started.is_some()
        {
            b.interval_ms
                .push(t0.duration_since(last).as_secs_f32() * 1000.0);
        }
        if b.ttff_ms.is_none() && pv.has_frame() {
            b.ttff_ms = Some(b.opened.elapsed().as_secs_f32() * 1000.0);
        }
        if b.started.is_none() {
            // Skip start-up (clock sync, first-frame hiccups).
            if pv.has_frame() && pv.player.position() > Duration::from_millis(1500) {
                let c = pv.player.counters();
                b.started = Some(bench::Started {
                    at: Instant::now(),
                    cpu0: bench::cpu_seconds_of("self").unwrap_or(0.0),
                    delivered0: c.delivered,
                    uploads0: pv.uploads,
                    qos0: c.qos_dropped,
                });
            }
            return;
        }
        b.ui_cost_ms.push(t0.elapsed().as_secs_f32() * 1000.0);
        let st = b.started.as_ref().expect("started");
        if st.at.elapsed().as_secs() < u64::from(b.secs) {
            return;
        }
        let wall = st.at.elapsed().as_secs_f64();
        let c = pv.player.counters();
        let mut cost = std::mem::take(&mut b.ui_cost_ms);
        let mut interval = std::mem::take(&mut b.interval_ms);
        cost.sort_by(f32::total_cmp);
        interval.sort_by(f32::total_cmp);
        let stats = |v: &[f32]| {
            [
                bench::percentile(v, 0.5),
                bench::percentile(v, 0.95),
                v.last().copied().unwrap_or(0.0),
            ]
        };
        let fps = pv.fps;
        let report = bench::Report {
            width: 0,
            height: 0,
            fps,
            wall,
            expected: f64::from(fps) * wall,
            delivered: c.delivered - st.delivered0,
            uploaded: pv.uploads - st.uploads0,
            qos_dropped: c.qos_dropped.saturating_sub(st.qos0),
            ui_passes: cost.len(),
            ui_cost: stats(&cost),
            interval: stats(&interval),
            cpu_pct: (bench::cpu_seconds_of("self").unwrap_or(0.0) - st.cpu0) / wall * 100.0,
            rss: bench::rss_mb_of("self").unwrap_or((0.0, 0.0)),
            ttff_ms: b.ttff_ms.unwrap_or(0.0),
        };
        let (w, h) = pv.video_size();
        let report = bench::Report {
            width: w,
            height: h,
            ..report
        };
        report.print("jizzcraft");
        self.bench = None;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn drive_screenshot(&mut self, ctx: &egui::Context) {
        let Some(path) = self.opts.screenshot.clone() else {
            return;
        };
        ctx.request_repaint();
        let shot = self.screenshot.as_ref().and_then(ScreenshotRequest::take);
        if let Some(img) = shot {
            write_screenshot(&img, &path);
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        } else if self.screenshot.is_none()
            && self.frame_no > 12
            && self.busy == 0
            && !self.thumbs.is_busy()
            && match &self.view {
                View::Player(pv) => {
                    pv.has_frame() && pv.player.position() > Duration::from_millis(400)
                }
                _ => true,
            }
        {
            // Let the last uploaded textures reach the screen before shooting.
            self.idle_frames += 1;
            if self.idle_frames < 6 {
                return;
            }
            self.screenshot = Some(ScreenshotRequest::send(ctx));
        }
    }

    // ---- panels ----------------------------------------------------------

    fn top_bar(&mut self, ui: &mut Ui) {
        egui::Panel::top("top_bar")
            .exact_size(48.0)
            .frame(
                egui::Frame::new()
                    .fill(BG)
                    .inner_margin(egui::Margin::ZERO)
                    .stroke(Stroke::NONE),
            )
            .show(ui, |ui| {
                let bar = ui.max_rect();
                let narrow = bar.width() < 1000.0;
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    // Logo cell, closed by a hairline.
                    ui.add_space(16.0);
                    if self.discreet() {
                        ui.label(
                            egui::RichText::new(crate::i18n::tr("Viewer"))
                                .color(MUTED)
                                .size(14.0),
                        );
                    } else {
                        ui.add_space(10.0);
                        widgets::wordmark(ui, 24.0);
                    }
                    ui.add_space(16.0);
                    let x = ui.cursor().left();
                    ui.painter().vline(x, bar.y_range(), Stroke::new(1.0, LINE));
                    ui.add_space(8.0);
                    for t in Tab::ALL {
                        if widgets::nav_tab(ui, crate::i18n::tr(t.label()), self.tab == t).clicked()
                        {
                            self.push("view.filter", json!({ "tab": t.label() }));
                        }
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if widgets::button_solid_bar(ui, crate::i18n::tr("Add folder")).clicked() {
                            self.push("library.import", json!({}));
                        }
                        ui.add_space(8.0);
                        ui.menu_button(theme::hud(crate::i18n::tr("Menu"), MUTED), |ui| {
                            if ui.button(crate::i18n::tr("Settings")).clicked() {
                                self.push("app.settings", json!({}));
                                ui.close();
                            }
                            #[cfg(feature = "network")]
                            if ui.button(crate::i18n::tr("Downloads")).clicked() {
                                self.push("view.downloads", json!({}));
                                ui.close();
                            }
                            #[cfg(feature = "network")]
                            if matches!(
                                crate::edition::browser_status(),
                                crate::edition::BrowserStatus::Installed(_)
                            ) && ui.button(crate::i18n::tr("Open the browser")).clicked()
                            {
                                self.push("browser.open", json!({}));
                                ui.close();
                            }
                            if ui.button(crate::i18n::tr("Welcome tour")).clicked() {
                                onboarding::reopen(ui.ctx());
                                ui.close();
                            }
                            if ui.button(crate::i18n::tr("Shortcuts")).clicked() {
                                self.push("docs.toggle", json!({}));
                                ui.close();
                            }
                        });
                        #[cfg(feature = "network")]
                        if !narrow {
                            ui.add_space(8.0);
                            status_chip::show(self, ui);
                        }
                        let x = ui.cursor().right();
                        ui.painter().vline(x, bar.y_range(), Stroke::new(1.0, LINE));
                        ui.add_space(12.0);
                        if narrow {
                            let discreet = self.discreet();
                            let share = self.cfg.screen_share_safe;
                            ui.menu_button(theme::hud(crate::i18n::tr("Privacy"), MUTED), |ui| {
                                if ui
                                    .selectable_label(discreet, crate::i18n::tr("Discreet"))
                                    .clicked()
                                {
                                    self.push("app.discreet.toggle", json!({}));
                                    ui.close();
                                }
                                if ui
                                    .selectable_label(share, crate::i18n::tr("Share-safe"))
                                    .clicked()
                                {
                                    self.push("app.share_safe.toggle", json!({}));
                                    ui.close();
                                }
                            });
                        } else {
                            if widgets::toggle_chip(
                                ui,
                                crate::i18n::tr("Discreet"),
                                self.discreet(),
                            )
                            .clicked()
                            {
                                self.push("app.discreet.toggle", json!({}));
                            }
                            ui.add_space(8.0);
                            if widgets::toggle_chip(
                                ui,
                                crate::i18n::tr("Share-safe"),
                                self.cfg.screen_share_safe,
                            )
                            .on_hover_text(crate::i18n::tr("Blur every thumbnail until hovered"))
                            .clicked()
                            {
                                self.push("app.share_safe.toggle", json!({}));
                            }
                        }
                        ui.add_space(12.0);
                        let w = (ui.available_width() - S).clamp(120.0, 260.0);
                        let resp = ui.add_sized(
                            [w, 28.0],
                            egui::TextEdit::singleline(&mut self.search)
                                .hint_text(crate::i18n::tr("Search"))
                                .id(egui::Id::unique("search"))
                                .margin(egui::Margin::symmetric(8, 6)),
                        );
                        if std::mem::take(&mut self.focus_search) {
                            resp.request_focus();
                        }
                        if resp.changed() {
                            self.refresh();
                        }
                    });
                });
            });
        // Hairline under the bar.
        let r = ui.min_rect();
        ui.painter()
            .hline(r.x_range(), r.top() + 48.0, theme::hairline());
    }

    fn breadcrumb(&mut self, ui: &mut Ui) {
        egui::Panel::top("breadcrumb")
            .exact_size(40.0)
            .frame(
                egui::Frame::new()
                    .fill(BG)
                    .inner_margin(egui::Margin::symmetric(24, 0)),
            )
            .show(ui, |ui| {
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    let brand = if self.discreet() {
                        "VIEWER"
                    } else {
                        "JIZZCRAFT"
                    };
                    let place = if self.extra.is_some() && !self.cfg.discreet {
                        self.view_label.to_uppercase()
                    } else if self.extra.is_some() {
                        "VIEW".to_owned()
                    } else {
                        crate::i18n::tr(self.tab.label()).to_owned()
                    };
                    let mut crumb = format!("{brand} / {}", place.to_uppercase());
                    if let View::Player(pv) = &self.view {
                        let name = if self.cfg.discreet {
                            "…"
                        } else {
                            pv.name.as_str()
                        };
                        crumb += &format!(" / {name}");
                        if let Some(i) = pv.index {
                            crumb += &format!("  [{}/{}]", i + 1, self.total);
                        }
                    }
                    if let View::Image(iv) = &self.view {
                        let name = if self.cfg.discreet {
                            "…"
                        } else {
                            iv.name.as_str()
                        };
                        crumb += &format!(" / {name}  [{}/{}]", iv.index + 1, self.total);
                    }
                    if !matches!(self.view, View::Library)
                        && widgets::toggle_chip(
                            ui,
                            &format!("← {}", crate::i18n::tr("Back")),
                            false,
                        )
                        .on_hover_text(crate::i18n::tr("Back to the library"))
                        .clicked()
                    {
                        self.push("viewer.close", json!({}));
                    }
                    widgets::mono_label(ui, &crumb, MUTED);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if self.stats.total > 0 {
                            let on = self.cfg.inspector_open;
                            if widgets::toggle_chip(ui, crate::i18n::tr("Inspector"), on).clicked()
                            {
                                self.push("inspector.toggle", json!({}));
                            }
                            if self.stats.total > 0 {
                                let mut chosen = Vec::new();
                                ui.menu_button(
                                    theme::hud(crate::i18n::tr("Library"), MUTED),
                                    |ui| {
                                        chosen = self.tools_menu(ui);
                                    },
                                );
                                for (name, args) in chosen {
                                    self.push(name, args);
                                }
                                if widgets::toggle_chip(ui, crate::i18n::tr("Save view"), false)
                                    .on_hover_text(crate::i18n::tr("Ctrl+S"))
                                    .clicked()
                                {
                                    self.push("views.save.open", json!({}));
                                }
                                if widgets::toggle_chip(
                                    ui,
                                    crate::i18n::tr("Shuffle"),
                                    self.sort == SortKey::Random,
                                )
                                .clicked()
                                {
                                    self.push("view.shuffle", json!({}));
                                }
                                // Room for the random, slideshow and triage
                                // chips and for what still follows (sort,
                                // counts); otherwise they stay in the menu.
                                let wide = ui.available_width() >= 640.0;
                                self.reach_chips(ui, wide);
                            }
                            let arrow = if self.sort_desc { "↓" } else { "↑" };
                            let label =
                                format!("Sort: {} {arrow}", crate::i18n::tr(self.sort.as_str()));
                            let mut pick: Option<SortKey> = None;
                            ui.menu_button(theme::hud(&crate::i18n::tr_dyn(&label), MUTED), |ui| {
                                let hide_hist = self.cfg.discreet || self.cfg.hide_history;
                                for k in SortKey::ALL {
                                    if k.is_history() && hide_hist {
                                        continue;
                                    }
                                    if ui.selectable_label(self.sort == k, k.as_str()).clicked() {
                                        pick = Some(k);
                                        ui.close();
                                    }
                                }
                            });
                            if let Some(k) = pick {
                                let desc = if k == self.sort {
                                    !self.sort_desc
                                } else {
                                    false
                                };
                                self.push("view.sort", json!({ "by": k.as_str(), "desc": desc }));
                            }
                            if self.extra.is_some() {
                                let on = self.org.loop_list;
                                if widgets::toggle_chip(ui, crate::i18n::tr("Loop list"), on)
                                    .clicked()
                                {
                                    self.push("view.loop_list", json!({}));
                                }
                            }
                            let mut text = format!("{} items", self.total);
                            if self.busy > 0 {
                                text += &format!(" · {}", crate::i18n::tr("Scanning…"));
                            }
                            widgets::mono_label(ui, &crate::i18n::tr_dyn(&text), FAINT);
                            if !self.org.marked.is_empty() {
                                let n = self.org.marked.len().to_string();
                                widgets::mono_label(
                                    ui,
                                    &crate::i18n::trf("{} selected", &[&n]),
                                    APP,
                                );
                            }
                        }
                    });
                });
            });
    }

    /// Action count of the funscript next to `m`, read on a worker thread the
    /// first time it is asked for. `None` until known, and when there is none.
    fn script_actions(&mut self, m: &Media) -> Option<usize> {
        while let Ok((id, n)) = self.script_rx.try_recv() {
            if self.script_counts.len() > 512 {
                self.script_counts.clear();
            }
            self.script_counts.insert(id, n);
        }
        match self.script_counts.get(&m.id) {
            Some(n) => *n,
            None => {
                // Mark as asked so one read is in flight at most.
                self.script_counts.insert(m.id, None);
                let (tx, ctx, id, path) = (
                    self.script_tx.clone(),
                    self.ctx.clone(),
                    m.id,
                    m.path.clone(),
                );
                std::thread::spawn(move || {
                    let n = jizzcraft_core::funscript::load_for(&path).map(|s| s.actions.len());
                    if n.is_some() {
                        let _ = tx.send((id, n));
                        ctx.request_repaint();
                    }
                });
                None
            }
        }
    }

    fn inspector(&mut self, ui: &mut Ui) {
        if !self.cfg.inspector_open || self.stats.total == 0 {
            return;
        }
        let media = self.selected_media();
        let discreet = self.discreet();
        egui::Panel::right("inspector")
            .default_size(272.0)
            .size_range(220.0..=420.0)
            .resizable(true)
            .frame(
                egui::Frame::new()
                    .fill(BG)
                    .inner_margin(egui::Margin::same(S as i8 * 2))
                    .stroke(theme::hairline()),
            )
            .show(ui, |ui| {
                widgets::mono_label(ui, crate::i18n::tr("Inspector"), MUTED);
                ui.add_space(S);
                widgets::hairline_h(ui);
                ui.add_space(S);
                let Some(m) = media else {
                    widgets::mono_label(
                        ui,
                        crate::i18n::tr("Select an item, then press Enter to open"),
                        FAINT,
                    );
                    return;
                };
                widgets::kv(
                    ui,
                    crate::i18n::tr("Name"),
                    if discreet { "—" } else { &m.name },
                );
                let path = m.path.to_string_lossy();
                let hide_path = discreet || self.opts.screenshot.is_some();
                widgets::kv(
                    ui,
                    crate::i18n::tr("Path"),
                    if hide_path { "hidden" } else { &path },
                );
                widgets::kv(ui, crate::i18n::tr("Type"), crate::i18n::tr(m.kind.label()));
                widgets::kv(ui, crate::i18n::tr("Size"), &fmt_size(m.size));
                widgets::kv(
                    ui,
                    crate::i18n::tr("Resolution"),
                    &match (m.width, m.height) {
                        (Some(w), Some(h)) => format!("{w} × {h}"),
                        _ => "—".into(),
                    },
                );
                widgets::kv(
                    ui,
                    crate::i18n::tr("Duration"),
                    &m.duration_ms.map_or("—".into(), fmt_duration),
                );
                widgets::kv(
                    ui,
                    crate::i18n::tr("Codec"),
                    m.codec.as_deref().unwrap_or("—"),
                );
                if m.kind == MediaKind::Video
                    && let Some(n) = self.script_actions(&m)
                {
                    widgets::kv(
                        ui,
                        crate::i18n::tr("Script"),
                        &crate::i18n::trf("{} actions", &[&n.to_string()]),
                    );
                }
                widgets::kv(ui, crate::i18n::tr("Added"), &fmt_date(m.added_at));
                widgets::kv(
                    ui,
                    crate::i18n::tr("Favorite"),
                    if m.favorite { "yes" } else { "no" },
                );
                let show_history = !discreet && !self.cfg.hide_history;
                if show_history {
                    widgets::kv(ui, crate::i18n::tr("Plays"), &m.play_count.to_string());
                    widgets::kv(
                        ui,
                        crate::i18n::tr("Last played"),
                        &m.last_played_at.map_or("—".into(), fmt_date),
                    );
                    if let Some(ms) = m.resume_ms {
                        widgets::kv(ui, crate::i18n::tr("Resume at"), &fmt_duration(ms));
                    }
                }
                if m.damaged > 0 {
                    ui.add_space(S);
                    let note = m.check_note.as_deref().unwrap_or("damaged");
                    ui.label(theme::spaced(
                        &format!("Damaged · {note}"),
                        10.0,
                        1.2,
                        DANGER,
                    ));
                } else if let Some(at) = m.checked_at {
                    widgets::kv(ui, crate::i18n::tr("Checked"), &fmt_date(at));
                }
                if m.missing {
                    ui.add_space(S);
                    ui.label(theme::spaced(
                        crate::i18n::tr("File missing on disk"),
                        10.0,
                        1.2,
                        DANGER,
                    ));
                }
                ui.add_space(S);
                ui.label(theme::hud(crate::i18n::tr("Rating"), theme::FAINT));
                if let Some(r) = widgets::rating_stars(ui, m.rating, 16.0) {
                    self.push("media.rate", json!({ "id": m.id, "rating": r }));
                }
                self.inspector_details(ui, m.id, discreet);
                if m.kind == MediaKind::Video {
                    ui.add_space(S);
                    widgets::eyebrow(ui, "", "Markers", "");
                    let marks = self.markers_of(m.id);
                    if marks.is_empty() {
                        ui.label(
                            egui::RichText::new(crate::i18n::tr("None yet"))
                                .size(11.0)
                                .color(theme::FAINT),
                        );
                    }
                    for mk in marks.iter().take(20) {
                        ui.horizontal(|ui| {
                            let label = if discreet || mk.label.is_empty() {
                                "—".to_owned()
                            } else {
                                mk.label.clone()
                            };
                            let r = ui.add(
                                egui::Label::new(
                                    egui::RichText::new(format!(
                                        "{}  {}",
                                        fmt_duration(mk.pos_ms),
                                        label
                                    ))
                                    .size(11.0)
                                    .color(TEXT),
                                )
                                .sense(Sense::click()),
                            );
                            if r.clicked() {
                                self.push(
                                    "player.seek",
                                    json!({ "pos": mk.pos_ms as f64 / 1000.0 }),
                                );
                            }
                            if ui
                                .small_button("×")
                                .on_hover_text(crate::i18n::tr("Remove marker"))
                                .clicked()
                            {
                                self.push("markers.remove", json!({ "marker_id": mk.id }));
                            }
                        });
                    }
                }
                self.thumb_section(ui, &m);
                ui.add_space(S * 2.0);
                ui.horizontal(|ui| {
                    let label = if m.favorite {
                        crate::i18n::tr("Unfavorite")
                    } else {
                        crate::i18n::tr("Favorite")
                    };
                    if widgets::button_outline(ui, label).clicked() {
                        self.push("media.favorite.toggle", json!({ "id": m.id }));
                    }
                    let hide = if m.hidden {
                        crate::i18n::tr("Unhide")
                    } else {
                        crate::i18n::tr("Hide")
                    };
                    if widgets::button_outline(ui, hide).clicked() {
                        self.push("media.hide", json!({ "id": m.id }));
                    }
                });
            });
    }

    fn central(&mut self, ui: &mut Ui) {
        self.bulk_bar(ui);
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG))
            .show(ui, |ui| {
                if matches!(self.view, View::Player(_)) {
                    let id = match &self.view {
                        View::Player(pv) => pv.media_id,
                        _ => None,
                    };
                    let ticks: Vec<u64> = id
                        .map(|id| self.markers_of(id).iter().map(|m| m.pos_ms).collect())
                        .unwrap_or_default();
                    let blur = self.cfg.discreet || self.cfg.screen_share_safe;
                    let (previews, autoplay) = (!self.cfg.no_previews, self.cfg.autoplay_next);
                    let discreet = self.cfg.discreet;
                    let heat_on = !self.cfg.no_funscript_heatmap;
                    let mut actions = Vec::new();
                    if let View::Player(pv) = &mut self.view {
                        pv.marker_ticks = ticks;
                        pv.blur_previews = blur;
                        pv.previews_enabled = previews;
                        pv.heat_enabled = heat_on;
                        pv.autoplay_on = autoplay;
                        pv.show(ui, discreet);
                        actions = std::mem::take(&mut pv.actions);
                    }
                    for (name, args) in actions {
                        self.push(&name, args);
                    }
                } else if matches!(self.view, View::Image(_)) {
                    self.image_view(ui);
                } else if self.stats.total == 0 {
                    self.empty_state(ui);
                } else if self.total == 0 {
                    self.no_results(ui);
                } else {
                    self.grid(ui);
                }
            });
    }

    fn no_results(&mut self, ui: &mut Ui) {
        let rect = ui.max_rect();
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            crate::i18n::tr("NO MATCHING ITEMS"),
            FontId::new(11.0, FontFamily::Monospace),
            FAINT,
        );
        if let Some(q) = crate::fun::steady(crate::fun::Quip::EmptyResults) {
            ui.painter().text(
                rect.center() + vec2(0.0, 24.0),
                Align2::CENTER_CENTER,
                q,
                FontId::new(12.0, FontFamily::Proportional),
                MUTED,
            );
        }
    }

    fn grid(&mut self, ui: &mut Ui) {
        let avail = ui.available_width();
        let cols = (((avail + 1.0) / (TILE_W + 1.0)).floor() as usize).max(1);
        let tile_w = ((avail - (cols as f32 - 1.0)) / cols as f32).floor();
        let tile_h = (tile_w * 0.62 + 44.0).round();
        let total = self.total as usize;
        let rows = total.div_ceil(cols);
        let discreet = self.discreet();
        let mut open: Option<usize> = None;
        let mut select: Option<(i64, u64)> = None;
        let mut fav_toggle: Option<i64> = None;
        let mut add_to: Option<i64> = None;
        let mut bulk: Option<(i64, jizzcraft_core::MediaPatch)> = None;
        let mut tile_rects: Vec<(i64, Rect)> = Vec::new();
        let mut band_start: Option<(egui::Pos2, f32, bool)> = None;
        let mods_now = ui.input(|i| i.modifiers);
        let mut wanted: Vec<Request> = Vec::new();
        let hide_all = discreet;
        let share_safe = self.cfg.screen_share_safe;
        let frame_no = self.frame_no;

        self.last_cols = cols;
        let mut area = egui::ScrollArea::vertical().auto_shrink(false);
        if let Some(target) = self.scroll_to.take() {
            let (offset, view_h) = self.grid_scroll;
            let top = (target as usize / cols) as f32 * tile_h;
            if top < offset {
                area = area.vertical_scroll_offset(top);
            } else if top + tile_h > offset + view_h {
                area = area.vertical_scroll_offset(top + tile_h - view_h);
            }
        }
        let out = area.show_rows(ui, tile_h, rows, |ui, range| {
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
            let start = (range.start * cols) as u64;
            let end = ((range.end * cols).min(total)) as u64;
            self.ensure_page(start, end);
            for row in range {
                ui.horizontal(|ui| {
                    for col in 0..cols {
                        let idx = (row * cols + col) as u64;
                        if idx >= self.total {
                            break;
                        }
                        let Some(m) = self.page.items.get((idx - self.page.offset) as usize) else {
                            break;
                        };
                        let state = match self.textures.get_mut(&m.id) {
                            Some(t) => {
                                t.used = frame_no;
                                ThumbState::Ready(&*t)
                            }
                            None if self.thumb_failed.contains(&m.id) || m.missing => {
                                ThumbState::Failed
                            }
                            None => {
                                wanted.push(Request {
                                    id: m.id,
                                    path: m.path.clone(),
                                    kind: m.kind,
                                    size: m.size,
                                    mtime: m.mtime,
                                    need_meta: m.kind == MediaKind::Video
                                        && m.duration_ms.is_none()
                                        && !self.meta_tried.contains(&m.id),
                                    thumb_ms: m.thumb_ms,
                                });
                                ThumbState::Loading
                            }
                        };
                        let (resp, star) = draw_tile(
                            ui,
                            m,
                            self.selected == Some(m.id),
                            (hide_all, share_safe),
                            state,
                            frame_no,
                            (vec2(tile_w, tile_h), idx),
                        );
                        let marked = self.org.marked.contains(&m.id);
                        if marked {
                            organize::paint_mark(ui.painter(), resp.rect);
                        }
                        tile_rects.push((m.id, resp.rect));
                        if resp.drag_started() && (mods_now.command || mods_now.shift) {
                            // Ctrl/Shift + drag: rubber band, not a drag and drop.
                            if let Some(p) = ui.input(|i| i.pointer.press_origin()) {
                                band_start = Some((p, self.grid_scroll.0, mods_now.command));
                            }
                        } else if resp.drag_started() {
                            let ids: Vec<i64> = if marked {
                                self.org.marked.iter().copied().collect()
                            } else {
                                vec![m.id]
                            };
                            resp.dnd_set_drag_payload(organize::DragIds(ids));
                        }
                        resp.context_menu(|ui| {
                            let mut patch = None;
                            if ui.button(crate::i18n::tr("Add to…")).clicked() {
                                add_to = Some(m.id);
                                ui.close();
                            }
                            ui.menu_button(crate::i18n::tr("Rate"), |ui| {
                                for r in 1..=5u8 {
                                    if ui.button(format!("{r}★")).clicked() {
                                        patch = Some(jizzcraft_core::MediaPatch {
                                            rating: Some(r),
                                            ..Default::default()
                                        });
                                        ui.close();
                                    }
                                }
                                if ui.button(crate::i18n::tr("Clear rating")).clicked() {
                                    patch = Some(jizzcraft_core::MediaPatch {
                                        rating: Some(0),
                                        ..Default::default()
                                    });
                                    ui.close();
                                }
                            });
                            let fav = if m.favorite {
                                crate::i18n::tr("Unfavorite")
                            } else {
                                crate::i18n::tr("Favorite")
                            };
                            if ui.button(fav).clicked() {
                                patch = Some(jizzcraft_core::MediaPatch {
                                    favorite: Some(!m.favorite),
                                    ..Default::default()
                                });
                                ui.close();
                            }
                            let hide = if m.hidden {
                                crate::i18n::tr("Unhide")
                            } else {
                                crate::i18n::tr("Hide")
                            };
                            if ui.button(hide).clicked() {
                                patch = Some(jizzcraft_core::MediaPatch {
                                    hidden: Some(!m.hidden),
                                    ..Default::default()
                                });
                                ui.close();
                            }
                            if let Some(p) = patch {
                                bulk = Some((m.id, p));
                            }
                        });
                        if star {
                            fav_toggle = Some(m.id);
                        } else if resp.clicked() {
                            select = Some((m.id, idx));
                        }
                        if resp.double_clicked() {
                            open = Some(idx as usize);
                        }
                    }
                });
            }
        });
        self.grid_scroll = (out.state.clamped_offset().y, out.inner_rect.height());
        self.thumbs.set_wanted(wanted);
        self.grid_band(ui, band_start, &tile_rects);
        if let Some((id, patch)) = bulk {
            // A tile outside the marks is the only target of its own menu.
            let ids = if self.org.marked.contains(&id) {
                self.target_ids()
            } else {
                vec![id]
            };
            self.org_bulk(ids, patch);
        }
        if let Some(id) = fav_toggle {
            self.push("media.favorite.toggle", json!({ "id": id }));
        }
        if let Some((id, idx)) = select {
            let mods = ui.input(|i| i.modifiers);
            self.org_click(id, idx, mods);
        }
        if let Some(id) = add_to {
            // A tile outside the marks is the only target of its own menu.
            let ids = if self.org.marked.contains(&id) {
                self.target_ids()
            } else {
                vec![id]
            };
            self.push("org.picker", json!({ "ids": ids }));
        }
        if let Some(idx) = open {
            self.push("media.open", json!({ "index": idx }));
        }
    }

    /// Rubber-band selection over the tiles drawn this frame (Ctrl+drag adds
    /// to the marks, Shift+drag replaces them). Tiles scrolled out of view are
    /// not reached: the band does not auto-scroll.
    fn grid_band(
        &mut self,
        ui: &mut Ui,
        start: Option<(egui::Pos2, f32, bool)>,
        tiles: &[(i64, Rect)],
    ) {
        if let Some((origin, offset, additive)) = start {
            let base = if additive {
                self.org.marked.clone()
            } else {
                Default::default()
            };
            self.org.begin_band(origin, offset, base);
        }
        let Some((origin, offset, base)) = self.org.band_state() else {
            return;
        };
        let (down, pos) = ui.input(|i| (i.pointer.primary_down(), i.pointer.latest_pos()));
        let Some(pos) = pos.filter(|_| down) else {
            self.org.end_band();
            return;
        };
        let shift = vec2(0.0, offset - self.grid_scroll.0);
        let band = Rect::from_two_pos(origin + shift, pos);
        let hits = organize::band_hits(band, tiles);
        self.org.marked = organize::band_marks(&base, &hits);
        ui.painter().rect(
            band,
            CornerRadius::ZERO,
            APP.gamma_multiply(0.12),
            egui::Stroke::new(1.0, APP),
            egui::StrokeKind::Inside,
        );
        ui.ctx().request_repaint();
    }

    fn image_view(&mut self, ui: &mut Ui) {
        let rect = ui.max_rect();
        let resp = ui.allocate_rect(rect, Sense::click_and_drag());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, CornerRadius::ZERO, BG);
        if self.slideshow.active {
            let text = if self.slideshow.paused {
                crate::i18n::tr("SLIDESHOW PAUSED · SPACE RESUMES · T STOPS")
            } else {
                crate::i18n::tr("SLIDESHOW · SPACE PAUSES · T STOPS")
            };
            let galley = painter.layout_job(theme::hud(text, TEXT));
            let at = rect.left_top() + vec2(16.0, 16.0);
            painter.rect_filled(
                Rect::from_min_size(at, galley.size() + vec2(16.0, 10.0)),
                CornerRadius::ZERO,
                BG.gamma_multiply(0.85),
            );
            painter.galley(at + vec2(8.0, 5.0), galley, TEXT);
        }
        let View::Image(iv) = &mut self.view else {
            return;
        };

        match (&iv.tex, &iv.error) {
            (_, Some(e)) => {
                painter.text(
                    rect.center(),
                    Align2::CENTER_CENTER,
                    format!("CANNOT DISPLAY THIS IMAGE\n{}", e.to_uppercase()),
                    FontId::new(12.0, FontFamily::Monospace),
                    DANGER,
                );
            }
            (None, None) => {
                painter.text(
                    rect.center(),
                    Align2::CENTER_CENTER,
                    crate::i18n::tr("LOADING…"),
                    FontId::new(12.0, FontFamily::Monospace),
                    MUTED,
                );
            }
            (Some(tex), None) => {
                let img = vec2(iv.size[0] as f32, iv.size[1] as f32);
                let fit = (rect.width() / img.x).min(rect.height() / img.y);
                let cur = match iv.zoom {
                    Zoom::Fit => fit,
                    Zoom::Scale(z) => z,
                };
                // Wheel zooms around the cursor; ctrl+wheel / pinch too.
                let (scroll, pinch, hover) = ui.input(|i| {
                    (
                        i.smooth_scroll_delta.y,
                        i.zoom_delta(),
                        i.pointer.hover_pos(),
                    )
                });
                let mut zoom = cur;
                if resp.hovered() {
                    zoom = (cur * pinch * (scroll * 0.0025).exp()).clamp(0.02, 40.0);
                }
                if (zoom - cur).abs() > f32::EPSILON {
                    let center = rect.center() + iv.pan;
                    let anchor = hover.unwrap_or(rect.center());
                    let d = (anchor - center) / cur;
                    iv.pan = anchor - d * zoom - rect.center();
                    iv.zoom = Zoom::Scale(zoom);
                }
                if resp.dragged() {
                    iv.pan += resp.drag_delta();
                    if iv.zoom == Zoom::Fit {
                        iv.zoom = Zoom::Scale(cur);
                    }
                }
                if resp.double_clicked() {
                    iv.pan = egui::Vec2::ZERO;
                    iv.zoom = if iv.zoom == Zoom::Fit {
                        Zoom::Scale(1.0)
                    } else {
                        Zoom::Fit
                    };
                }
                // Keep the image from being dragged out of the viewport.
                let z = match iv.zoom {
                    Zoom::Fit => fit,
                    Zoom::Scale(z) => z,
                };
                let max = ((img * z - rect.size()) / 2.0).max(egui::Vec2::ZERO);
                iv.pan = egui::vec2(iv.pan.x.clamp(-max.x, max.x), iv.pan.y.clamp(-max.y, max.y));
                if iv.zoom == Zoom::Fit {
                    iv.pan = egui::Vec2::ZERO;
                }
                let shown = Rect::from_center_size(rect.center() + iv.pan, img * z);
                painter.image(
                    tex.id(),
                    shown,
                    Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
                // HUD.
                let label = match iv.zoom {
                    Zoom::Fit => format!("FIT · {}×{}", iv.size[0], iv.size[1]),
                    Zoom::Scale(z) => format!("{:.0}% · {}×{}", z * 100.0, iv.size[0], iv.size[1]),
                };
                let hud = Rect::from_min_size(
                    egui::pos2(rect.left() + S, rect.bottom() - 28.0 - S),
                    vec2(label.chars().count() as f32 * 8.2 + 20.0, 28.0),
                );
                painter.rect_filled(hud, CornerRadius::same(1), BG);
                painter.rect_stroke(
                    hud,
                    CornerRadius::same(1),
                    theme::hairline(),
                    StrokeKind::Inside,
                );
                painter.text(
                    hud.center(),
                    Align2::CENTER_CENTER,
                    label,
                    FontId::new(11.0, FontFamily::Monospace),
                    TEXT,
                );
            }
        }
    }

    fn empty_state(&mut self, ui: &mut Ui) {
        let rect = ui.max_rect();
        let p = ui.painter().clone();
        widgets::corner_crosshairs(&p, rect, 16.0);

        let discreet = self.discreet();
        let col_w = (rect.width() - 96.0).clamp(280.0, 1040.0);
        let head = (rect.width() * 0.055).clamp(36.0, 64.0);
        let col = Rect::from_center_size(rect.center(), vec2(col_w, rect.height() - 64.0));
        ui.scope_builder(
            UiBuilder::new()
                .max_rect(col)
                .layout(Layout::top_down(Align::Center)),
            |ui| {
                ui.spacing_mut().item_spacing = vec2(S * 2.0, S * 2.0);
                let used = if discreet { 280.0 } else { 520.0 };
                ui.add_space(((col.height() - used) * 0.5).max(0.0));
                // Icon with a soft offset shadow, no white box.
                let (r, _) = ui.allocate_exact_size(vec2(96.0, 96.0), Sense::hover());
                let tex = if discreet {
                    &self.viewer_icon
                } else {
                    &self.peach
                };
                let uv = Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
                ui.painter().image(
                    tex.id(),
                    r.translate(vec2(0.0, 6.0)),
                    uv,
                    Color32::from_black_alpha(70),
                );
                ui.painter().image(tex.id(), r, uv, Color32::WHITE);
                if !discreet {
                    let wm = ui.painter().layout_job(widgets::wordmark_job(24.0));
                    let w = wm.size().x + 48.0 + 12.0;
                    ui.allocate_ui_with_layout(
                        vec2(w, 32.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            widgets::wordmark(ui, 24.0);
                        },
                    );
                }
                ui.label(headline(head, col_w.min(900.0)));
                let sub = if discreet {
                    crate::i18n::tr("Your library, in a native app. Offline, and yours.")
                } else {
                    crate::i18n::tr(
                        "Add a folder. Your images and videos are indexed in place and \
                         never modified. No account, no ads, no network.",
                    )
                };
                ui.scope(|ui| {
                    ui.set_max_width(576.0);
                    ui.add(
                        egui::Label::new(egui::RichText::new(sub).size(16.0).color(MUTED)).wrap(),
                    );
                });
                if let Some(q) = crate::fun::steady(crate::fun::Quip::Welcome) {
                    ui.label(egui::RichText::new(q).size(13.0).italics().color(FAINT));
                }
                ui.horizontal(|ui| {
                    let w = 220.0 + 150.0 + 12.0;
                    ui.add_space(((col_w - w) * 0.5).max(0.0));
                    if widgets::button_solid_hero(ui, crate::i18n::tr("Add folder")).clicked() {
                        self.push("library.import", json!({}));
                    }
                    if widgets::button_outline_hero(ui, crate::i18n::tr("Shortcuts")).clicked() {
                        self.push("docs.toggle", json!({}));
                    }
                });
                if !discreet {
                    ui.label(theme::hud(
                        crate::i18n::tr("Offline · No ads · Free and open source"),
                        FAINT,
                    ));
                    ui.add_space(S);
                    let cells = [
                        (
                            "",
                            crate::i18n::tr("Point it at a folder"),
                            crate::i18n::tr("Indexed in place, never modified."),
                        ),
                        (
                            "",
                            crate::i18n::tr("Browse by keyboard"),
                            crate::i18n::tr("Filter, favorite and play without the mouse."),
                        ),
                        (
                            "",
                            crate::i18n::tr("Stays offline"),
                            crate::i18n::tr("No account, no ads, no network."),
                        ),
                    ];
                    let w = col_w.min(900.0);
                    let (grid, _) = ui.allocate_exact_size(vec2(w, 112.0), Sense::hover());
                    let cw = (w - 2.0) / 3.0;
                    let g = ui.painter().clone();
                    g.rect_filled(grid, CornerRadius::ZERO, LINE);
                    for (i, (n, title, body)) in cells.iter().enumerate() {
                        let cell = Rect::from_min_size(
                            grid.min + vec2(i as f32 * (cw + 1.0), 0.0),
                            vec2(cw, 112.0),
                        );
                        g.rect_filled(cell, CornerRadius::ZERO, BG);
                        g.text(
                            cell.right_top() + vec2(-12.0, 12.0),
                            Align2::RIGHT_TOP,
                            *n,
                            FontId::new(10.0, FontFamily::Monospace),
                            FAINT,
                        );
                        g.text(
                            cell.min + vec2(16.0, 16.0),
                            Align2::LEFT_TOP,
                            *title,
                            FontId::new(18.0, theme::title_family()),
                            TEXT,
                        );
                        let job = egui::text::LayoutJob::simple(
                            (*body).to_owned(),
                            FontId::new(13.0, FontFamily::Proportional),
                            MUTED,
                            cw - 32.0,
                        );
                        let galley = g.layout_job(job);
                        g.galley(cell.min + vec2(16.0, 48.0), galley, MUTED);
                    }
                    g.rect_stroke(
                        grid,
                        CornerRadius::ZERO,
                        Stroke::new(1.0, LINE),
                        StrokeKind::Inside,
                    );
                }
            },
        );
    }

    /// 18+ gate, shown until confirmed (persisted in the config).
    /// The only part of the app that asks for ID and accepts a click.
    fn age_gate(&mut self, ui: &mut Ui) {
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG))
            .show(ui, |ui| {
                let rect = ui.max_rect();
                let p = ui.painter().clone();
                widgets::corner_crosshairs(&p, rect, 16.0);
                let col = Rect::from_center_size(rect.center(), vec2(640.0_f32.min(rect.width() - 96.0), 320.0));
                ui.scope_builder(UiBuilder::new().max_rect(col), |ui| {
                    ui.spacing_mut().item_spacing = vec2(S * 2.0, S * 2.0);
                    ui.horizontal(|ui| {
                        widgets::badge(ui, "18", 28.0);
                        widgets::mono_label(ui, crate::i18n::tr("Age check"), MUTED);
                    });
                    ui.label(
                        egui::RichText::new(crate::i18n::tr("You must be 18 or older."))
                            .font(FontId::new(44.0, theme::title_family()))
                            .color(Color32::WHITE),
                    );
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(crate::i18n::tr(
                                "This application is for adults only and manages local media. \
                                 Nothing leaves this machine. By continuing you confirm that you are at least 18 years old.",
                            ))
                            .size(13.0)
                            .color(MUTED),
                        )
                        .wrap(),
                    );
                    if let Some(q) = crate::fun::steady(crate::fun::Quip::AgeGate) {
                        ui.label(egui::RichText::new(q).size(13.0).italics().color(FAINT));
                    }
                    ui.add_space(S);
                    ui.horizontal(|ui| {
                        if widgets::button_solid(ui, crate::i18n::tr("I am 18 or older")).clicked() {
                            self.push("app.age.confirm", json!({}));
                        }
                        if widgets::button_outline(ui, crate::i18n::tr("Exit")).clicked() {
                            self.push("app.quit", json!({}));
                        }
                    });
                });
            });
    }

    fn toasts_ui(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        self.toasts.retain(|t| t.until > now);
        if self.toasts.is_empty() {
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(500));
        egui::Area::new(egui::Id::unique("toasts"))
            .anchor(Align2::RIGHT_BOTTOM, vec2(-S * 2.0, -S * 2.0))
            .order(egui::Order::Tooltip)
            .show(ctx, |ui| {
                for t in &self.toasts {
                    let shown = crate::i18n::tr_dyn(&t.text).into_owned();
                    let (edge, fg) = match t.kind {
                        ToastKind::Info => (LINE_STRONG, TEXT),
                        ToastKind::Error => (DANGER, TEXT),
                    };
                    egui::Frame::new()
                        .fill(RAISED)
                        .stroke(Stroke::new(1.0, edge))
                        .inner_margin(egui::Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.label(egui::RichText::new(&shown).size(12.0).color(fg));
                        });
                }
            });
    }

    fn docs_window(&mut self, ctx: &egui::Context) {
        if !self.show_docs {
            return;
        }
        let mut open = true;
        egui::Window::new(crate::i18n::tr("DOCS"))
            .open(&mut open)
            .collapsible(false)
            .default_width(420.0)
            .show(ctx, |ui| {
                let lh = self.cfg.left_hand;
                egui::ScrollArea::vertical()
                    .max_height(480.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        for (ctx, rows) in keys::docs(lh) {
                            widgets::eyebrow(ui, "", crate::i18n::tr(ctx.title()), "");
                            for r in rows {
                                widgets::kv(ui, r.keys, crate::i18n::tr(r.doc));
                            }
                            ui.add_space(S);
                        }
                    });
                ui.add_space(S);
                if widgets::toggle_chip(ui, crate::i18n::tr("Left-hand keys"), lh).clicked() {
                    self.push("app.left_hand.toggle", json!({}));
                }
                ui.add_space(S);
                ui.label(
                    egui::RichText::new(if cfg!(feature = "network") {
                        "Network build: it connects only to the indexers you add and to BitTorrent \
                             peers. No account, no telemetry."
                    } else {
                        crate::i18n::tr("Everything stays on this machine. No account, no telemetry, no network.")
                    })
                    .color(MUTED),
                );
            });
        self.show_docs = open;
    }
}

impl eframe::App for JizzApp {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.frame_no += 1;
        self.sync_appearance(&ctx);
        // The inactivity lock is tested by the root before this app is drawn
        // (`Gate::tick`), and by its own timer when no frame is drawn at all.
        // Jokes never show on a shared screen, in discreet mode or disguised.
        // Comedy, like this app, is best enjoyed alone.
        crate::fun::set_enabled(
            !self.cfg.no_jokes
                && !self.cfg.discreet
                && !self.cfg.screen_share_safe
                && !self.opts.disguised,
        );
        if let View::Player(pv) = &self.view
            && let Some(n) = pv.player.take_notice()
        {
            self.toast(ToastKind::Info, n);
        }
        // A reopened stream (audio switch) goes back to where it was.
        if let View::Player(pv) = &mut self.view
            && let Some((at, paused)) = pv.pending_resume
            && matches!(
                pv.player.state(),
                jizzcraft_media::player::PlayState::Playing
                    | jizzcraft_media::player::PlayState::Paused
            )
        {
            pv.pending_resume = None;
            pv.player.seek(at, true);
            if paused {
                pv.player.pause();
            }
        }
        if std::mem::take(&mut self.pending_minimize) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        }
        // Files dropped on the window: a source definition or a torrent.
        // (Windowing systems deliver files, not links.)
        #[cfg(feature = "network")]
        for f in ctx.input(|i| i.raw.dropped_files.clone()) {
            let p = f.path().to_path_buf();
            match p
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase)
                .as_deref()
            {
                Some("json") => self.push("sources.import", json!({ "path": p })),
                Some("torrent") => self.push("fetch.play", json!({ "torrent_path": p })),
                _ => {}
            }
        }
        self.poll_jobs();
        self.poll_thumbs(&ctx);
        self.handle_shortcuts(&ctx);
        self.update_title(&ctx);
        self.org_tick();

        if !self.cfg.age_confirmed && !self.cfg.skip_age_gate {
            self.age_gate(ui);
            self.toasts_ui(&ctx);
            self.drain_queue();
            self.drive_screenshot(&ctx);
            return;
        }
        // First-run tour (and "Welcome tour" from the menu): takes the window.
        if onboarding::show(self, ui) {
            self.toasts_ui(&ctx);
            self.drain_queue();
            self.drive_screenshot(&ctx);
            return;
        }

        let t0 = Instant::now();
        let due = match &mut self.view {
            View::Player(pv) if pv.media_id.is_some() => {
                let ended = pv.player.state() == PlayState::Ended && !pv.ended_flushed;
                if ended {
                    pv.ended_flushed = true;
                }
                ended
                    || (pv.player.state() == PlayState::Playing
                        && pv.last_write.elapsed() >= Duration::from_secs(5))
            }
            _ => false,
        };
        if due {
            self.flush_progress();
        }
        self.tick_autoplay(&ctx);
        self.tick_slideshow(&ctx);
        if let (View::Player(pv), Some(rs)) = (&mut self.view, &self.render_state) {
            pv.pump(rs);
            if pv.player.state() == PlayState::Playing {
                // Timeline/clock refresh; frames themselves wake the UI.
                ctx.request_repaint_after(Duration::from_millis(100));
            }
        }
        let chrome = !matches!(&self.view, View::Player(pv) if pv.fullscreen);
        if chrome {
            self.top_bar(ui);
            if self.read_only {
                egui::Panel::top("read-only-banner").show(ui, |ui| {
                    ui.label(
                        egui::RichText::new(crate::i18n::tr(
                            "This library was made by a newer version; it is open read-only.",
                        ))
                        .color(DANGER),
                    );
                });
            }
            self.breadcrumb(ui);
            self.inspector(ui);
            self.sidebar(ui);
        }
        self.central(ui);
        self.save_view_dialog(&ctx);
        self.remove_folder_dialog(&ctx);
        self.move_folder_dialog(&ctx);
        self.picker_window(&ctx);
        self.org_confirm_window(&ctx);
        self.tag_alias_window(&ctx);
        self.org_drag_ghost(&ctx);
        self.triage_strip(&ctx);
        self.toasts_ui(&ctx);
        self.docs_window(&ctx);
        #[cfg(feature = "network")]
        {
            self.downloads_window(&ctx);
            send_card::poll_and_show(self, &ctx);
            self.browser_tick();
        }
        self.settings_window(&ctx);
        self.interop_window(&ctx);
        self.duplicates_window(&ctx);
        self.vault_windows(&ctx);

        self.drain_queue();
        self.drive_bench(&ctx, t0);
        self.drive_screenshot(&ctx);
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        BG.to_normalized_gamma_f32()
    }
}

fn register_ui_commands(reg: &mut Registry<JizzApp>) {
    // Same names as core: in the UI, scans run off-thread.
    reg.register(
        "library.import",
        "Import a folder (dialog if no path given)",
        |app, args| {
            match args.get("path").and_then(Value::as_str) {
                Some(p) => app.start_scan(Some(PathBuf::from(p))),
                None => app.pick_folder(),
            }
            Ok(json!({ "started": true }))
        },
    );
    reg.register(
        "library.remove.ask",
        "Ask before forgetting an imported folder: {path, name, items}",
        |app, args| {
            let path = args
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| jizzcraft_core::Error::Invalid("missing `path`".into()))?;
            let name = args.get("name").and_then(Value::as_str).unwrap_or("");
            let items = args.get("items").and_then(Value::as_u64).unwrap_or(0);
            app.remove_folder = Some((PathBuf::from(path), name.to_owned(), items));
            Ok(json!({}))
        },
    );
    reg.register(
        "library.remove",
        "Forget an imported folder and its media rows, never the files: {path}",
        |app, args| {
            let path = args
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| jizzcraft_core::Error::Invalid("missing `path`".into()))?;
            if app.busy > 0 {
                return Err(jizzcraft_core::Error::Invalid(
                    crate::i18n::tr("Wait for the scan to finish first").into(),
                ));
            }
            let root = PathBuf::from(path);
            if !app.db.folders()?.iter().any(|(_, p)| *p == root) {
                return Err(jizzcraft_core::Error::NotFound("imported folder".into()));
            }
            // Backup, chunked delete and FTS triggers run off the UI thread
            // with a private connection; one toast with counts at the end.
            let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            app.remove_cancel = Some(cancel.clone());
            app.busy += 1;
            let (tx, ctx, opener, r) = (
                app.tx.clone(),
                app.ctx.clone(),
                app.opener.clone(),
                root.clone(),
            );
            let ticket = JobTicket::new(&app.jobs);
            std::thread::spawn(move || {
                let _ticket = ticket;
                let result = opener
                    .open()
                    .and_then(|mut db| db.remove_folder_safely(&r, &cancel, &mut |_| {}))
                    .map_err(|e| e.to_string())
                    .and_then(|o| o.ok_or_else(|| "not found".to_owned()));
                let _ = tx.send(JobMsg::Removed { root: r, result });
                ctx.request_repaint();
            });
            Ok(json!({ "started": true }))
        },
    );
    reg.register(
        "library.remove.cancel",
        "Stop the folder removal in progress (rows already dropped stay dropped; a backup was kept)",
        |app, _| {
            if let Some(c) = &app.remove_cancel {
                c.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            Ok(json!({ "cancelling": app.remove_cancel.is_some() }))
        },
    );
    reg.register(
        "library.rescan",
        "Rescan every imported folder",
        |app, _| {
            app.start_scan(None);
            Ok(json!({ "started": true }))
        },
    );
    reg.register(
        "media.favorite.toggle",
        "Toggle favorite: {id}",
        |app, args| {
            let id = args
                .get("id")
                .and_then(Value::as_i64)
                .or(app.selected)
                .ok_or_else(|| jizzcraft_core::Error::Invalid("nothing selected".into()))?;
            let fav = app.db.toggle_favorite(id)?;
            app.refresh();
            Ok(json!({ "id": id, "favorite": fav }))
        },
    );
    reg.register(
        "media.rate",
        "Set star rating: {rating: 0..5, id?}",
        |app, args| {
            let id = app
                .target_id(&args)
                .ok_or_else(|| jizzcraft_core::Error::Invalid("nothing selected".into()))?;
            let r = args
                .get("rating")
                .and_then(Value::as_u64)
                .filter(|r| *r <= 5)
                .ok_or_else(|| jizzcraft_core::Error::Invalid("`rating` must be 0..=5".into()))?
                as u8;
            app.db.set_rating(id, r)?;
            app.refresh();
            Ok(json!({ "id": id, "rating": r }))
        },
    );
    reg.register(
        "media.hide",
        "Hide or unhide in the library (database only): {id?, hidden?}",
        |app, args| {
            let id = app
                .target_id(&args)
                .ok_or_else(|| jizzcraft_core::Error::Invalid("nothing selected".into()))?;
            let hidden = match args.get("hidden").and_then(Value::as_bool) {
                Some(h) => {
                    app.db.set_hidden(id, h)?;
                    h
                }
                None => app.db.toggle_hidden(id)?,
            };
            app.refresh();
            Ok(json!({ "id": id, "hidden": hidden }))
        },
    );
    reg.register(
        "markers.add",
        "Add a marker at a position: {pos_ms?, label?, id?} (current position by default)",
        |app, args| {
            let id = app
                .target_id(&args)
                .ok_or_else(|| jizzcraft_core::Error::Invalid("nothing selected".into()))?;
            let pos = match args.get("pos_ms").and_then(Value::as_u64) {
                Some(p) => p,
                None => match &app.view {
                    View::Player(pv) => pv.player.position().as_millis() as u64,
                    _ => return Err(jizzcraft_core::Error::Invalid("no video is playing".into())),
                },
            };
            let label = args.get("label").and_then(Value::as_str).unwrap_or("");
            let m = app.db.add_marker(id, pos, label)?;
            app.generation += 1;
            Ok(serde_json::to_value(m).expect("marker"))
        },
    );
    reg.register(
        "markers.remove",
        "Delete a marker: {marker_id}",
        |app, args| {
            let mid = args
                .get("marker_id")
                .and_then(Value::as_i64)
                .ok_or_else(|| jizzcraft_core::Error::Invalid("missing `marker_id`".into()))?;
            let removed = app.db.remove_marker(mid)?;
            app.generation += 1;
            Ok(json!({ "removed": removed }))
        },
    );
    reg.register(
        "history.clear",
        "Forget play history and resume points: {id?}",
        |app, args| {
            let id = args.get("id").and_then(Value::as_i64);
            let n = app.db.clear_history(id)?;
            app.refresh();
            Ok(json!({ "cleared": n }))
        },
    );
    reg.register(
        "history.pause",
        "Stop (true) or resume (false) recording history: {paused}",
        |app, args| {
            let paused = args
                .get("paused")
                .and_then(Value::as_bool)
                .ok_or_else(|| jizzcraft_core::Error::Invalid("missing `paused`".into()))?;
            app.db
                .set_setting("history.enabled", if paused { "0" } else { "1" })?;
            Ok(json!({ "paused": paused }))
        },
    );
    reg.register(
        "history.visible.toggle",
        "Show or hide play history in the UI",
        |app, _| {
            app.cfg.hide_history = !app.cfg.hide_history;
            app.save_cfg();
            Ok(json!({ "hidden": app.cfg.hide_history }))
        },
    );
    reg.register(
        "view.apply",
        "Apply a built-in/saved view or a filter: {name} | {spec, label?}",
        |app, args| {
            let (spec, label) = if let Some(name) = args.get("name").and_then(Value::as_str) {
                if let Some(b) = jizzcraft_core::view::builtin(name) {
                    ((b.spec)(), b.label.to_owned())
                } else {
                    let v = app
                        .db
                        .view(name)?
                        .ok_or_else(|| jizzcraft_core::Error::NotFound(format!("view `{name}`")))?;
                    (Filter::from_json(&v.spec)?, v.name)
                }
            } else {
                let f = Filter::from_json(args.get("spec").unwrap_or(&Value::Null))?;
                let label = args
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or("Filtered")
                    .to_owned();
                (f, label)
            };
            app.close_view();
            app.tab = Tab::Library;
            app.sort = spec.sort;
            app.sort_desc = spec.desc;
            app.extra = Some(spec);
            app.view_label = label;
            app.search.clear();
            app.selected_index = None;
            app.refresh();
            Ok(json!({}))
        },
    );
    reg.register("view.shuffle", "Shuffle the current list", |app, _| {
        app.seed = app.seed.wrapping_mul(1664525).wrapping_add(1013904223) | 1;
        app.sort = SortKey::Random;
        if let Some(x) = &mut app.extra {
            x.sort = SortKey::Random;
        }
        app.refresh();
        Ok(json!({ "seed": app.seed }))
    });
    reg.register("view.random", "Open a random item of the list", |app, _| {
        let entropy = {
            use std::hash::{BuildHasher, Hasher};
            let mut h = std::collections::hash_map::RandomState::new().build_hasher();
            h.write_u128(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0),
            );
            h.finish()
        };
        let f = app.filter();
        if let Some((idx, _)) = app.db.random_index(&f, entropy)? {
            app.open_index(idx);
        }
        Ok(json!({}))
    });
    reg.register(
        "view.slideshow",
        "Slideshow: {action: start|stop|toggle|pause, interval_s?}",
        |app, args| {
            if let Some(n) = args.get("interval_s").and_then(Value::as_u64) {
                app.slideshow.interval = n.clamp(1, 600);
            }
            let act = args
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("toggle");
            match act {
                "pause" => app.slideshow.paused = !app.slideshow.paused,
                "stop" => {
                    app.slideshow = Slideshow {
                        interval: app.slideshow.interval,
                        ..Default::default()
                    }
                }
                "start" | "toggle" => {
                    if app.slideshow.active && act == "toggle" {
                        app.slideshow.active = false;
                        app.slideshow.next_at = None;
                    } else {
                        app.slideshow.active = true;
                        app.slideshow.paused = false;
                        app.slideshow.next_at = None;
                        if matches!(app.view, View::Library) {
                            let start = app.selected_index.unwrap_or(0);
                            app.open_index(start);
                        }
                    }
                }
                other => {
                    return Err(jizzcraft_core::Error::Invalid(format!(
                        "unknown slideshow action `{other}`"
                    )));
                }
            }
            Ok(json!({ "active": app.slideshow.active, "paused": app.slideshow.paused }))
        },
    );
    reg.register(
        "triage.start",
        "Review the inbox one item at a time: nothing is ever deleted",
        |app, _| {
            let spec = jizzcraft_core::view::builtin("inbox")
                .map(|b| (b.spec)())
                .unwrap_or_default();
            app.tab = Tab::Library;
            app.sort = spec.sort;
            app.sort_desc = spec.desc;
            app.extra = Some(spec);
            app.view_label = "Inbox".into();
            app.search.clear();
            app.refresh();
            if app.total == 0 {
                app.toast(ToastKind::Info, crate::i18n::tr("Inbox is empty"));
                return Ok(json!({ "started": false }));
            }
            app.triage = Some(Triage {
                undo: Vec::new(),
                start_total: app.total,
                done: 0,
            });
            app.open_index(0);
            Ok(json!({ "started": true, "items": app.total }))
        },
    );
    reg.register(
        "triage.keep",
        "Keep the item and leave the inbox",
        |app, _| {
            app.triage_act(None, None);
            Ok(json!({}))
        },
    );
    reg.register(
        "triage.hide",
        "Hide the item (reversible, database only)",
        |app, _| {
            app.triage_act(None, Some(true));
            Ok(json!({}))
        },
    );
    reg.register(
        "triage.fav",
        "Favorite the item and leave the inbox",
        |app, _| {
            app.triage_act(Some(true), None);
            Ok(json!({}))
        },
    );
    reg.register("triage.undo", "Undo the last triage decision", |app, _| {
        let Some(t) = &mut app.triage else {
            return Ok(json!({}));
        };
        let Some((id, idx, fav, hidden, inbox)) = t.undo.pop() else {
            return Ok(json!({}));
        };
        t.done = t.done.saturating_sub(1);
        let patch = jizzcraft_core::MediaPatch {
            favorite: Some(fav),
            hidden: Some(hidden),
            inbox: Some(inbox),
            ..Default::default()
        };
        app.db.patch(id, &patch)?;
        app.refresh();
        app.triage_show(idx);
        Ok(json!({}))
    });
    reg.register("triage.exit", "Leave triage", |app, _| {
        app.triage = None;
        app.close_view();
        app.extra = None;
        app.view_label.clear();
        app.refresh();
        Ok(json!({}))
    });
    reg.register(
        "app.disguise.set",
        "Launch as \"Viewer\" from the next start: {on: bool}",
        |app, args| {
            let on = args
                .get("on")
                .and_then(Value::as_bool)
                .ok_or_else(|| jizzcraft_core::Error::Invalid("missing `on`".into()))?;
            app.cfg.disguise = on;
            app.save_cfg();
            app.toast(
                ToastKind::Info,
                crate::i18n::tr("Takes effect at the next launch"),
            );
            Ok(json!({ "disguise": on }))
        },
    );
    reg.register("sidebar.toggle", "Show or hide the sidebar", |app, _| {
        app.cfg.sidebar_closed = !app.cfg.sidebar_closed;
        app.save_cfg();
        Ok(json!({}))
    });
    reg.register(
        "views.save.open",
        "Ask for a name and save the current filter",
        |app, _| {
            app.save_view = Some(String::new());
            Ok(json!({}))
        },
    );
    reg.register("views.save", "Save a view: {name, spec}", |app, args| {
        let name = args
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| jizzcraft_core::Error::Invalid("missing `name`".into()))?;
        let f = Filter::from_json(args.get("spec").unwrap_or(&Value::Null))?;
        let id = app.db.save_view(name, &f)?;
        app.generation += 1;
        let saved = crate::i18n::tr("View saved");
        let text = match crate::fun::quip(crate::fun::Quip::ViewSaved) {
            Some(q) => format!("{saved} · {q}"),
            None => saved.to_owned(),
        };
        app.toast(ToastKind::Info, text);
        Ok(json!({ "id": id }))
    });
    reg.register(
        "views.delete",
        "Delete a saved view: {name}",
        |app, args| {
            let name = args
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| jizzcraft_core::Error::Invalid("missing `name`".into()))?;
            let deleted = app.db.delete_view(name)?;
            app.generation += 1;
            Ok(json!({ "deleted": deleted }))
        },
    );
    reg.register("view.filter", "Switch tab: {tab}", |app, args| {
        let tab = args.get("tab").and_then(Value::as_str).and_then(Tab::parse);
        match tab {
            Some(t) => {
                app.close_view();
                app.tab = t;
                app.extra = None;
                app.view_label.clear();
                app.refresh();
                Ok(json!({}))
            }
            None => Err(jizzcraft_core::Error::Invalid("unknown tab".into())),
        }
    });
    reg.register("media.open", "Open a media item: {index}", |app, args| {
        if let Some(idx) = args.get("index").and_then(Value::as_u64) {
            app.open_index(idx);
        }
        Ok(json!({}))
    });
    reg.register("viewer.close", "Back to the library", |app, _| {
        app.close_view();
        Ok(json!({}))
    });
    reg.register(
        "viewer.step",
        "Previous / next item: {delta}",
        |app, args| {
            let d = args.get("delta").and_then(Value::as_i64).unwrap_or(1);
            app.step_view(d);
            Ok(json!({}))
        },
    );
    reg.register(
        "viewer.zoom",
        "Zoom: {mode: fit|actual|in|out}",
        |app, args| {
            if let View::Image(iv) = &mut app.view {
                let cur = match iv.zoom {
                    Zoom::Scale(z) => z,
                    Zoom::Fit => 1.0,
                };
                match args.get("mode").and_then(Value::as_str) {
                    Some("fit") => {
                        iv.zoom = Zoom::Fit;
                        iv.pan = egui::Vec2::ZERO;
                    }
                    Some("actual") => iv.zoom = Zoom::Scale(1.0),
                    Some("in") => iv.zoom = Zoom::Scale((cur * 1.25).min(40.0)),
                    Some("out") => iv.zoom = Zoom::Scale((cur / 1.25).max(0.02)),
                    _ => {}
                }
            }
            Ok(json!({}))
        },
    );
    reg.register("player.toggle", "Play / pause", |app, _| {
        if let View::Player(pv) = &app.view {
            if pv.player.state() == PlayState::Ended {
                pv.player.replay();
            } else {
                pv.player.toggle();
            }
        }
        Ok(json!({}))
    });
    reg.register(
        "player.seek",
        "Seek: {delta: seconds} or {pos: seconds}",
        |app, args| {
            if let View::Player(pv) = &app.view {
                if let Some(d) = args.get("delta").and_then(Value::as_i64) {
                    pv.player.seek_relative(d);
                } else if let Some(p) = args.get("pos").and_then(Value::as_f64) {
                    pv.player.seek(Duration::from_secs_f64(p.max(0.0)), true);
                }
            }
            Ok(json!({}))
        },
    );
    reg.register(
        "player.volume",
        "Volume: {delta} or {value} in 0..1",
        |app, args| {
            let mut new = None;
            if let View::Player(pv) = &mut app.view {
                let cur = pv.player.volume();
                let v = match (
                    args.get("value").and_then(Value::as_f64),
                    args.get("delta").and_then(Value::as_f64),
                ) {
                    (Some(v), _) => v,
                    (_, Some(d)) => cur + d,
                    _ => cur,
                };
                pv.player.set_volume(v);
                pv.player.set_muted(false);
                new = Some(pv.player.volume() as f32);
            }
            if let Some(v) = new {
                app.cfg.volume = Some(v);
                app.save_cfg();
            }
            Ok(json!({}))
        },
    );
    reg.register(
        "player.speed",
        "Playback speed: {value} | {delta} | {reset: true} | {cycle: true}",
        |app, args| {
            let View::Player(pv) = &app.view else {
                return Ok(json!({}));
            };
            let cur = pv.player.rate();
            let next = if args.get("reset").and_then(Value::as_bool) == Some(true) {
                1.0
            } else if args.get("cycle").and_then(Value::as_bool) == Some(true) {
                const STEPS: [f64; 6] = [0.5, 0.75, 1.0, 1.25, 1.5, 2.0];
                STEPS
                    .iter()
                    .copied()
                    .find(|s| *s > cur + 0.01)
                    .unwrap_or(STEPS[0])
            } else if let Some(v) = args.get("value").and_then(Value::as_f64) {
                v
            } else if let Some(d) = args.get("delta").and_then(Value::as_f64) {
                cur + d
            } else {
                cur
            };
            pv.player.set_rate(next);
            Ok(json!({ "rate": pv.player.rate() }))
        },
    );
    reg.register(
        "player.loop",
        "A-B loop: {action: cycle|clear} or {a_ms?, b_ms?}",
        |app, args| {
            let View::Player(pv) = &app.view else {
                return Ok(json!({}));
            };
            let pos = pv.player.position();
            let (a, b) = pv.player.loop_points();
            let ms = |k: &str| {
                args.get(k)
                    .and_then(Value::as_u64)
                    .map(Duration::from_millis)
            };
            if args.get("a_ms").is_some() || args.get("b_ms").is_some() {
                pv.player.set_loop(ms("a_ms"), ms("b_ms"));
            } else if args.get("action").and_then(Value::as_str) == Some("clear") {
                pv.player.set_loop(None, None);
            } else {
                match (a, b) {
                    (None, None) => pv.player.set_loop(Some(pos), None),
                    (Some(a), None) => {
                        let (lo, hi) = if pos > a { (a, pos) } else { (pos, a) };
                        pv.player.set_loop(Some(lo), Some(hi));
                    }
                    _ => pv.player.set_loop(None, None),
                }
            }
            let (a, b) = pv.player.loop_points();
            Ok(json!({
                "a_ms": a.map(|d| d.as_millis() as u64),
                "b_ms": b.map(|d| d.as_millis() as u64),
            }))
        },
    );
    reg.register(
        "player.frame",
        "Step one frame: {delta: 1|-1}",
        |app, args| {
            if let View::Player(pv) = &app.view {
                let fwd = args.get("delta").and_then(Value::as_i64).unwrap_or(1) >= 0;
                pv.player.step_frame(fwd, pv.fps);
            }
            Ok(json!({}))
        },
    );
    reg.register(
        "player.marker.jump",
        "Jump to the next or previous marker: {dir: next|prev}",
        |app, args| {
            let View::Player(pv) = &app.view else {
                return Ok(json!({}));
            };
            let pos = pv.player.position().as_millis() as u64;
            let next = args.get("dir").and_then(Value::as_str) != Some("prev");
            let target = if next {
                pv.marker_ticks
                    .iter()
                    .copied()
                    .filter(|m| *m > pos + 500)
                    .min()
            } else {
                pv.marker_ticks
                    .iter()
                    .copied()
                    .filter(|m| *m + 1500 < pos)
                    .max()
            };
            if let Some(t) = target {
                pv.player.seek(Duration::from_millis(t), true);
            }
            Ok(json!({ "pos_ms": target }))
        },
    );
    reg.register(
        "player.subs",
        "Subtitles: {track: n|null} | {action: cycle} | {delta_ms: n} | {reset_delay: true}",
        |app, args| {
            let View::Player(pv) = &mut app.view else {
                return Ok(json!({}));
            };
            let mut saved = None;
            if let Some(t) = args.get("track") {
                saved = pv.subs.set_active(t.as_u64().map(|n| n as usize));
            } else if args.get("action").and_then(Value::as_str) == Some("cycle") {
                saved = pv.subs.cycle();
            } else if let Some(d) = args.get("delta_ms").and_then(Value::as_i64) {
                pv.subs.nudge(d);
            } else if args.get("reset_delay").and_then(Value::as_bool) == Some(true) {
                pv.subs.reset_delay();
            }
            let out = json!({
                "track": pv.subs.active(),
                "tracks": pv.subs.len(),
                "delay_ms": pv.subs.delay_ms(),
            });
            if saved.is_some() {
                app.cfg.subs = saved;
                app.save_cfg();
            }
            Ok(out)
        },
    );
    reg.register(
        "player.heatmap.toggle",
        "Show or hide the funscript heatmap on the timeline",
        |app, _| {
            app.cfg.no_funscript_heatmap = !app.cfg.no_funscript_heatmap;
            app.save_cfg();
            Ok(json!({ "heatmap": !app.cfg.no_funscript_heatmap }))
        },
    );
    reg.register(
        "player.autoplay.toggle",
        "Play the next item when a video ends",
        |app, _| {
            app.cfg.autoplay_next = !app.cfg.autoplay_next;
            app.autoplay_at = None;
            app.save_cfg();
            Ok(json!({ "autoplay": app.cfg.autoplay_next }))
        },
    );
    reg.register(
        "player.preview",
        "Show the scrub preview popup at {pos: seconds}",
        |app, args| {
            if let View::Player(pv) = &mut app.view {
                pv.force_preview = args
                    .get("pos")
                    .and_then(Value::as_f64)
                    .map(Duration::from_secs_f64);
            }
            Ok(json!({}))
        },
    );
    reg.register("player.mute", "Toggle mute", |app, _| {
        if let View::Player(pv) = &mut app.view {
            let m = !pv.player.muted();
            pv.player.set_muted(m);
        }
        Ok(json!({}))
    });
    reg.register("player.fullscreen", "Toggle fullscreen", |app, _| {
        if let View::Player(pv) = &mut app.view {
            pv.fullscreen = !pv.fullscreen;
            app.ctx
                .send_viewport_cmd(egui::ViewportCommand::Fullscreen(pv.fullscreen));
        }
        Ok(json!({}))
    });
    reg.register(
        "player.back",
        "Leave fullscreen, or go back to the library",
        |app, _| {
            if app.autoplay_at.take().is_some() {
                // Esc cancels a pending autoplay before it leaves the video.
                app.cfg.autoplay_next = false;
                app.save_cfg();
                return Ok(json!({ "cancelled": true }));
            }
            let fullscreen = matches!(&app.view, View::Player(pv) if pv.fullscreen);
            if fullscreen {
                if let View::Player(pv) = &mut app.view {
                    pv.fullscreen = false;
                    app.ctx
                        .send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
                }
            } else {
                app.close_view();
            }
            Ok(json!({}))
        },
    );
    reg.register(
        "player.quality",
        "Pick a stream quality: {index?: n}, omit for automatic",
        |app, a| {
            if let View::Player(pv) = &mut app.view {
                let idx = a.get("index").and_then(Value::as_u64).map(|n| n as usize);
                pv.manual_variant = idx;
                pv.player.set_variant(idx);
            }
            Ok(json!({}))
        },
    );
    reg.register(
        "player.quality.next",
        "Cycle stream quality: automatic, then each variant",
        |app, _| {
            if let View::Player(pv) = &mut app.view {
                let n = pv.player.variants().len();
                if n > 1 {
                    pv.manual_variant = match pv.manual_variant {
                        None => Some(0),
                        Some(i) if i + 1 < n => Some(i + 1),
                        Some(_) => None,
                    };
                    pv.player.set_variant(pv.manual_variant);
                }
            }
            Ok(json!({}))
        },
    );
    reg.register("player.replay", "Restart from the beginning", |app, _| {
        if let View::Player(pv) = &app.view {
            pv.player.replay();
        }
        Ok(json!({}))
    });
    reg.register(
        "app.share_safe.toggle",
        "Blur thumbnails until hovered",
        |app, _| {
            app.cfg.screen_share_safe = !app.cfg.screen_share_safe;
            app.save_cfg();
            Ok(json!({ "screen_share_safe": app.cfg.screen_share_safe }))
        },
    );
    reg.register("app.age.confirm", "Confirm the 18+ age gate", |app, _| {
        app.cfg.age_confirmed = true;
        app.save_cfg();
        Ok(json!({}))
    });
    reg.register(
        "app.age.skip",
        "Skip the 18+ gate at start: {on?: bool}",
        |app, args| {
            let on = args
                .get("on")
                .and_then(Value::as_bool)
                .unwrap_or(!app.cfg.skip_age_gate);
            app.cfg.skip_age_gate = on;
            app.save_cfg();
            Ok(json!({ "skip_age_gate": on }))
        },
    );
    reg.register("app.quit", "Quit the application", |app, _| {
        app.ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        Ok(json!({}))
    });
    reg.register("app.discreet.toggle", "Toggle discreet mode", |app, _| {
        app.cfg.discreet = !app.cfg.discreet;
        app.save_cfg();
        Ok(json!({ "discreet": app.cfg.discreet }))
    });
    reg.register(
        "app.vault.lock",
        "Lock the encrypted library (back to the passphrase screen)",
        |app, _| Ok(json!({ "locked": app.lock_vault() })),
    );
    reg.register(
        "app.boss_key",
        "Pause, mute, discreet mode, minimize",
        |app, _| {
            app.boss_key();
            Ok(json!({}))
        },
    );
    reg.register(
        "app.panic.set",
        "Choose the video the panic switch opens: {path?, clear?}",
        |app, args| {
            if args.get("clear").and_then(Value::as_bool) == Some(true) {
                app.cfg.panic_video = None;
                app.save_cfg();
                return Ok(json!({ "set": false }));
            }
            let path = args
                .get("path")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .or_else(|| {
                    rfd::FileDialog::new()
                        .add_filter("Video", &["mp4", "mkv", "webm", "mov", "avi", "m4v"])
                        .pick_file()
                });
            let Some(path) = path else {
                return Ok(json!({ "set": app.cfg.panic_video.is_some() }));
            };
            if !path.is_file() {
                return Err(jizzcraft_core::Error::Invalid("not a file".into()));
            }
            app.cfg.panic_video = Some(path);
            app.save_cfg();
            Ok(json!({ "set": true }))
        },
    );
    reg.register(
        "app.panic.maths",
        "Panic: jump full-screen to the chosen video (boss key if none)",
        |app, _| {
            let target = app.cfg.panic_video.clone().filter(|p| p.is_file());
            let Some(path) = target else {
                // Nothing usable configured: do the safe thing, hide.
                app.boss_key();
                return Ok(json!({ "opened": false }));
            };
            app.cancel_pending_streams();
            app.org_panic();
            app.cfg.discreet = true;
            app.autoplay_at = None;
            app.slideshow.active = false;
            app.save_cfg();
            // No library row: no history, no resume point, no counted play.
            app.open_player(None, String::new(), &path, None);
            if let View::Player(pv) = &mut app.view {
                pv.player.set_muted(false);
                pv.fullscreen = true;
                pv.autoplay_on = false;
                pv.previews_enabled = false;
            }
            app.ctx
                .send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
            Ok(json!({ "opened": true }))
        },
    );
    reg.register(
        "inspector.toggle",
        "Show or hide the inspector",
        |app, _| {
            app.cfg.inspector_open = !app.cfg.inspector_open;
            app.save_cfg();
            Ok(json!({}))
        },
    );
    reg.register(
        "view.sort",
        "Sort the library: {by: name|added|size|duration, desc?}",
        |app, args| {
            let by = args
                .get("by")
                .and_then(Value::as_str)
                .and_then(SortKey::parse)
                .ok_or_else(|| jizzcraft_core::Error::Invalid("unknown sort key".into()))?;
            app.sort = by;
            app.sort_desc = args.get("desc").and_then(Value::as_bool).unwrap_or(false);
            if let Some(x) = &mut app.extra {
                x.sort = by;
                x.desc = app.sort_desc;
            }
            app.cfg.sort = Some(by.as_str().to_owned());
            app.cfg.sort_desc = app.sort_desc;
            app.save_cfg();
            app.selected_index = None;
            app.refresh();
            Ok(json!({}))
        },
    );
    reg.register("view.search.focus", "Focus the search box", |app, _| {
        app.focus_search = true;
        Ok(json!({}))
    });
    reg.register("view.search.clear", "Clear the search box", |app, _| {
        // Esc first lets go of marked tiles.
        if app.org_escape() {
            return Ok(json!({}));
        }
        app.search.clear();
        app.refresh();
        Ok(json!({}))
    });
    reg.register(
        "view.select.move",
        "Move the grid selection: {dx, dy}",
        |app, args| {
            let dx = args.get("dx").and_then(Value::as_i64).unwrap_or(0);
            let dy = args.get("dy").and_then(Value::as_i64).unwrap_or(0);
            let cur = app.selected_index;
            let next = move_index(cur, dx, dy, app.last_cols, app.total);
            if let Some(i) = next {
                app.select_index(i);
            }
            Ok(json!({ "index": next }))
        },
    );
    reg.register(
        "view.select.edge",
        "Select the first or last item: {to: first|last}",
        |app, args| {
            let last = args.get("to").and_then(Value::as_str) == Some("last");
            if app.total > 0 {
                app.select_index(if last { app.total - 1 } else { 0 });
            }
            Ok(json!({}))
        },
    );
    reg.register("view.open_selected", "Open the selected item", |app, _| {
        if let Some(i) = app.selected_index {
            app.open_index(i);
        }
        Ok(json!({}))
    });
    reg.register(
        "app.left_hand.toggle",
        "Toggle the left-hand (WASD) key preset",
        |app, _| {
            app.cfg.left_hand = !app.cfg.left_hand;
            app.save_cfg();
            if app.cfg.left_hand
                && let Some(q) = crate::fun::quip(crate::fun::Quip::OneHand)
            {
                app.toast(ToastKind::Info, q);
            }
            Ok(json!({ "left_hand": app.cfg.left_hand }))
        },
    );
    reg.register(
        "app.jokes.toggle",
        "Turn playful messages on or off",
        |app, _| {
            app.cfg.no_jokes = !app.cfg.no_jokes;
            app.save_cfg();
            Ok(json!({ "jokes": !app.cfg.no_jokes }))
        },
    );
    reg.register(
        "app.language",
        "Set the interface language: {lang: en|fr|es|de|it|pt}",
        |app, args| {
            let code = args
                .get("lang")
                .and_then(Value::as_str)
                .ok_or_else(|| jizzcraft_core::Error::Invalid("missing `lang`".into()))?;
            let lang = crate::i18n::Lang::parse(code)
                .ok_or_else(|| jizzcraft_core::Error::Invalid("unsupported language".into()))?;
            crate::i18n::set(lang);
            app.cfg.language = Some(lang.code().to_owned());
            app.save_cfg();
            Ok(json!({ "lang": lang.code() }))
        },
    );
    organize::register(reg);
    reg.register("docs.toggle", "Show or hide the docs window", |app, _| {
        app.show_docs = !app.show_docs;
        Ok(json!({}))
    });
}

/// New grid index after moving by `(dx, dy)` cells; `None` when the library is empty.
/// Moves clamp at the edges, and the first move from no selection lands on 0.
fn move_index(cur: Option<u64>, dx: i64, dy: i64, cols: usize, total: u64) -> Option<u64> {
    if total == 0 {
        return None;
    }
    let Some(cur) = cur else {
        return Some(0);
    };
    let step = dx + dy * cols.max(1) as i64;
    Some((cur as i64 + step).clamp(0, total as i64 - 1) as u64)
}

fn headline(size: f32, width: f32) -> egui::text::LayoutJob {
    use egui::{TextFormat, text::LayoutJob};
    let fmt = TextFormat {
        font_id: FontId::new(size, theme::title_family()),
        color: Color32::WHITE,
        extra_letter_spacing: size * -0.035,
        ..Default::default()
    };
    let mut job = LayoutJob::default();
    job.wrap.max_width = width;
    job.halign = Align::Center;
    job.append(crate::i18n::tr("Your private media library."), 0.0, fmt);
    job
}

fn draw_tile(
    ui: &mut Ui,
    m: &Media,
    selected: bool,
    (discreet, share_safe): (bool, bool),
    state: ThumbState<'_>,
    frame_no: u64,
    (size, idx): (egui::Vec2, u64),
) -> (egui::Response, bool) {
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click_and_drag());
    let star_rect =
        Rect::from_center_size(rect.right_bottom() + vec2(-20.0, -22.0), vec2(28.0, 28.0));
    let star_clicked = resp.clicked()
        && ui
            .input(|i| i.pointer.interact_pos())
            .is_some_and(|p| star_rect.contains(p));
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::ZERO, BG);
    let body = Rect::from_min_max(rect.min, egui::pos2(rect.max.x, rect.max.y - 44.0));
    let inner = body.shrink2(vec2(0.0, 0.0));
    p.rect_filled(inner, CornerRadius::ZERO, SUNKEN);
    match state {
        ThumbState::Ready(t) => {
            // Discreet / screen-share-safe: blurred until hovered (discreet: always).
            let blur = discreet || (share_safe && !resp.hovered());
            let tex = if blur { &t.blur } else { &t.full };
            // "Cover" fit: crop the long side so the tile is always filled.
            let (tw, th) = (t.size[0], t.size[1]);
            let tile_aspect = inner.width() / inner.height();
            let img_aspect = tw / th;
            let uv = if img_aspect > tile_aspect {
                let w = tile_aspect / img_aspect;
                Rect::from_min_max(
                    egui::pos2((1.0 - w) / 2.0, 0.0),
                    egui::pos2((1.0 + w) / 2.0, 1.0),
                )
            } else {
                let h = img_aspect / tile_aspect;
                Rect::from_min_max(
                    egui::pos2(0.0, (1.0 - h) / 2.0),
                    egui::pos2(1.0, (1.0 + h) / 2.0),
                )
            };
            p.image(tex.id(), inner, uv, Color32::WHITE);
        }
        ThumbState::Loading => {
            // Subtle pulse while the thumbnail is being generated.
            let t = (frame_no as f32 * 0.08).sin() * 0.5 + 0.5;
            let a = (10.0 + 18.0 * t) as u8;
            p.rect_filled(inner, CornerRadius::ZERO, Color32::from_white_alpha(a));
            p.text(
                body.center(),
                Align2::CENTER_CENTER,
                "…",
                FontId::new(14.0, FontFamily::Monospace),
                LINE.gamma_multiply(2.2),
            );
        }
        ThumbState::Failed => {
            p.text(
                body.center(),
                Align2::CENTER_CENTER,
                if m.missing { "MISSING" } else { "NO PREVIEW" },
                FontId::new(10.0, FontFamily::Monospace),
                if m.missing {
                    DANGER
                } else {
                    LINE.gamma_multiply(2.2)
                },
            );
        }
    }
    // Type badge.
    let badge = Rect::from_min_size(rect.min + vec2(8.0, 8.0), vec2(44.0, 16.0));
    p.rect_filled(badge, CornerRadius::ZERO, BG.gamma_multiply(0.6));
    p.text(
        badge.center(),
        Align2::CENTER_CENTER,
        if m.hidden {
            crate::i18n::tr("HIDDEN")
        } else {
            crate::i18n::tr(m.kind.label())
        },
        FontId::new(9.0, FontFamily::Monospace),
        if m.hidden { DANGER } else { MUTED },
    );
    if m.rating > 0 {
        let at = rect.right_bottom() + vec2(-48.0, -22.0);
        widgets::star_icon(p, at, 9.0, true, APP);
        p.text(
            at + vec2(7.0, 0.0),
            Align2::LEFT_CENTER,
            m.rating.to_string(),
            FontId::new(10.0, FontFamily::Monospace),
            MUTED,
        );
    }
    // Faint index number, top right.
    p.text(
        rect.right_top() + vec2(-8.0, 8.0),
        Align2::RIGHT_TOP,
        format!("{:03}", idx + 1),
        FontId::new(9.0, FontFamily::Monospace),
        FAINT,
    );
    if m.favorite || resp.hovered() {
        widgets::star_icon(
            p,
            star_rect.center(),
            14.0,
            m.favorite,
            if m.favorite { APP } else { MUTED },
        );
    }
    if m.missing {
        p.rect_stroke(
            body,
            CornerRadius::ZERO,
            Stroke::new(1.0, DANGER),
            StrokeKind::Inside,
        );
    }
    // Caption: name + duration or resolution.
    let name = if discreet {
        "• • •".to_owned()
    } else {
        m.title.clone().unwrap_or_else(|| m.name.clone())
    };
    let meta = match m.kind {
        MediaKind::Video => m.duration_ms.map(fmt_duration),
        MediaKind::Image => m.width.zip(m.height).map(|(w, h)| format!("{w}×{h}")),
    }
    .unwrap_or_else(|| "—".into());
    let cap = Rect::from_min_max(egui::pos2(rect.min.x, rect.max.y - 44.0), rect.max);
    let cap_text = Rect::from_min_max(cap.min, egui::pos2(cap.max.x - 32.0, cap.max.y));
    p.with_clip_rect(cap_text).text(
        cap.min + vec2(10.0, 7.0),
        Align2::LEFT_TOP,
        &name,
        FontId::new(12.0, FontFamily::Proportional),
        TEXT,
    );
    p.text(
        cap.min + vec2(10.0, 25.0),
        Align2::LEFT_TOP,
        meta,
        FontId::new(10.5, FontFamily::Monospace),
        FAINT,
    );

    // Shared hairlines: right and bottom edge only, so neighbours do not double up.
    p.vline(rect.max.x - 0.5, rect.y_range(), theme::hairline());
    p.hline(rect.x_range(), rect.max.y - 0.5, theme::hairline());
    if selected {
        p.rect_stroke(
            rect,
            CornerRadius::ZERO,
            Stroke::new(2.0, APP),
            StrokeKind::Inside,
        );
    } else if resp.hovered() {
        p.rect_stroke(
            rect,
            CornerRadius::ZERO,
            Stroke::new(1.0, LINE_STRONG),
            StrokeKind::Inside,
        );
    }
    if resp.has_focus() {
        p.rect_stroke(
            rect,
            CornerRadius::ZERO,
            Stroke::new(2.0, ACCENT_INK),
            StrokeKind::Inside,
        );
    }
    (resp, star_clicked)
}

fn upload_thumb(ctx: &egui::Context, id: i64, t: &Thumb, used: u64) -> ThumbTex {
    let mk = |name: String, r: &jizzcraft_media::service::Rgba| {
        let img = egui::ColorImage::from_rgba_unmultiplied([r.w as usize, r.h as usize], &r.data);
        ctx.load_texture(name, img, egui::TextureOptions::LINEAR)
    };
    ThumbTex {
        full: mk(format!("thumb-{id}"), &t.full),
        blur: mk(format!("blur-{id}"), &t.blur),
        size: [t.full.w as f32, t.full.h as f32],
        used,
    }
}

/// Full-resolution decode for the viewer (EXIF orientation applied, capped to
/// the GPU texture limit). Runs on a worker thread.
fn decode_for_view(path: &std::path::Path) -> Result<egui::ColorImage, String> {
    use image::ImageDecoder;
    let reader = image::ImageReader::open(path)
        .map_err(|e| format!("cannot open: {e}"))?
        .with_guessed_format()
        .map_err(|e| format!("cannot read: {e}"))?;
    let mut decoder = reader
        .into_decoder()
        .map_err(|e| format!("unsupported format: {e}"))?;
    let orientation = decoder.orientation().ok();
    let mut img =
        image::DynamicImage::from_decoder(decoder).map_err(|e| format!("decode failed: {e}"))?;
    if let Some(o) = orientation {
        img.apply_orientation(o);
    }
    if img.width().max(img.height()) > MAX_VIEW_SIDE {
        img = img.resize(
            MAX_VIEW_SIDE,
            MAX_VIEW_SIDE,
            image::imageops::FilterType::Triangle,
        );
    }
    let rgba = img.to_rgba8();
    let size = [rgba.width() as usize, rgba.height() as usize];
    Ok(egui::ColorImage::from_rgba_unmultiplied(
        size,
        rgba.as_raw(),
    ))
}

pub fn fmt_size(bytes: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

pub fn fmt_duration(ms: u64) -> String {
    let s = ms / 1000;
    format!("{:02}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
}

/// `YYYY-MM-DD` from Unix seconds (civil-from-days, no chrono dependency).
pub fn fmt_date(secs: i64) -> String {
    let z = secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::root::Lockable;

    fn scripted_opts(db: &std::path::Path) -> Options {
        // Every app under test caches under a temporary home, never the
        // user's own cache directory.
        let home = crate::test_support::isolate_home();
        assert_eq!(jizzcraft_core::paths::cache_dir(), home.join("cache"));
        Options {
            db_path: Some(db.to_path_buf()),
            // A supplied config: no start-up doctor, quick check or prune.
            config: Some(Config::default()),
            ..Default::default()
        }
    }

    /// The real app, built without a window, locked the way the root does.
    #[test]
    fn locking_the_real_app_cancels_jobs_and_frees_the_key() {
        use jizzcraft_core::vault::KdfParams;
        use std::sync::atomic::Ordering::SeqCst;
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("library.db");
        let media = dir.path().join("media");
        std::fs::create_dir(&media).unwrap();
        drop(Db::open(&db_path).unwrap());
        let fast = KdfParams {
            m_cost: 19456,
            t_cost: 2,
            p_cost: 1,
        };
        jizzcraft_core::vault_convert::enable(&db_path, "a long enough passphrase", fast).unwrap();

        let unlocked = crate::root::unlock_blocking(&db_path, "a long enough passphrase").unwrap();
        let ctx = egui::Context::default();
        let mut app = JizzApp::open(
            &ctx,
            None,
            scripted_opts(&db_path),
            Library::from_unlocked(unlocked),
        )
        .unwrap();
        assert!(app.vault_active());
        let key = Arc::downgrade(app.opener.key.as_ref().unwrap());
        let thumb_keys = Arc::downgrade(app.thumb_keys.as_ref().unwrap());
        assert!(
            !app.workers_finished(),
            "decode threads are alive while open"
        );

        // A scan is a job: it holds a ticket until it ends, then the count
        // is back to zero.
        app.start_scan(Some(media));
        for _ in 0..400 {
            if app.jobs_finished() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(app.jobs_finished(), "scan job released its ticket");

        // A job that is still running keeps the lock from completing.
        let held = JobTicket::new(&app.jobs);
        assert!(!app.jobs_finished());
        assert!(app.lock_vault());
        assert!(app.take_lock_request());
        assert!(!app.take_lock_request(), "one request, one lock");
        app.begin_lock();
        assert!(app.lock_cancel.load(SeqCst), "jobs were told to stop");
        assert!(!app.jobs_finished());
        drop(held);
        assert!(app.jobs_finished());

        // The decode threads leave on their own after `begin_lock`; the root
        // waits for them before it shows "Locked".
        let end = Instant::now() + Duration::from_secs(10);
        while !app.workers_finished() {
            assert!(Instant::now() < end, "thumbnail workers never left");
            std::thread::sleep(Duration::from_millis(5));
        }

        drop(app);
        assert!(key.upgrade().is_none(), "the database key is gone");
        assert!(
            thumb_keys.upgrade().is_none(),
            "the thumbnail keys are gone"
        );
    }

    /// A real app on an encrypted library, built without a window.
    fn encrypted_app(dir: &std::path::Path) -> (JizzApp, PathBuf) {
        use jizzcraft_core::vault::KdfParams;
        let db_path = dir.join("library.db");
        drop(Db::open(&db_path).unwrap());
        let fast = KdfParams {
            m_cost: 19456,
            t_cost: 2,
            p_cost: 1,
        };
        jizzcraft_core::vault_convert::enable(&db_path, "a long enough passphrase", fast).unwrap();
        let unlocked = crate::root::unlock_blocking(&db_path, "a long enough passphrase").unwrap();
        let app = JizzApp::open(
            &egui::Context::default(),
            None,
            scripted_opts(&db_path),
            Library::from_unlocked(unlocked),
        )
        .unwrap();
        (app, db_path)
    }

    fn secret(s: &str) -> zeroize::Zeroizing<String> {
        zeroize::Zeroizing::new(s.to_owned())
    }

    #[test]
    fn a_conversion_is_refused_while_a_job_runs_and_in_the_wrong_mode() {
        use crate::root::{ConvertKind, ConvertRequest};
        use vault_ui::FormError;
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _p) = encrypted_app(dir.path());
        let req = |kind| ConvertRequest {
            kind,
            pass: secret("a long enough passphrase"),
            new_pass: None,
        };
        // Already encrypted: enabling again makes no sense.
        assert_eq!(
            app.request_convert(req(ConvertKind::Enable)),
            Err(FormError::Unavailable)
        );
        // A running job holds the library: wait for it.
        let held = JobTicket::new(&app.jobs);
        assert_eq!(
            app.request_convert(req(ConvertKind::Disable)),
            Err(FormError::BusyJobs)
        );
        assert!(!app.take_convert_request().is_some());
        drop(held);
        assert_eq!(app.request_convert(req(ConvertKind::Disable)), Ok(()));
        // One at a time.
        assert_eq!(
            app.request_convert(req(ConvertKind::Change)),
            Err(FormError::Unavailable)
        );
        let taken = app.take_convert_request().expect("picked up by the root");
        assert_eq!(taken.kind, ConvertKind::Disable);
        assert!(
            app.keys().is_some(),
            "keys are kept for a refused conversion"
        );
    }

    #[test]
    fn a_clear_library_cannot_be_disabled_or_changed() {
        use crate::root::{ConvertKind, ConvertRequest};
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("library.db");
        let lib = Library::open_plain(&db_path).unwrap();
        let mut app = JizzApp::open(
            &egui::Context::default(),
            None,
            scripted_opts(&db_path),
            lib,
        )
        .unwrap();
        for kind in [ConvertKind::Disable, ConvertKind::Change] {
            let r = ConvertRequest {
                kind,
                pass: secret("x"),
                new_pass: None,
            };
            assert!(app.request_convert(r).is_err());
        }
        let r = ConvertRequest {
            kind: ConvertKind::Enable,
            pass: secret("a long enough passphrase"),
            new_pass: None,
        };
        assert_eq!(app.request_convert(r), Ok(()));
        assert!(app.keys().is_none());
    }

    #[test]
    fn auto_lock_uses_the_same_path_as_the_menu() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _p) = encrypted_app(dir.path());
        let now = Instant::now();
        let long_ago = now - Duration::from_secs(3600);

        // Never: idle forever, nothing happens.
        app.cfg.autolock_minutes = Some(0);
        app.autolock = vault_ui::AutoLock::new(long_ago);
        assert!(!app.idle_due(now));
        assert_eq!(app.idle_deadline(now), None);

        // Idle past the delay: due, and the deadline is known to the timer.
        app.cfg.autolock_minutes = Some(5);
        app.autolock = vault_ui::AutoLock::new(long_ago);
        assert!(app.idle_due(now));
        app.touch(now);
        assert!(!app.idle_due(now));
        assert_eq!(
            app.idle_deadline(now),
            Some(now + Duration::from_secs(300)),
            "the timer thread sleeps until this instant"
        );
    }

    #[test]
    fn auto_lock_does_nothing_on_a_clear_library() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("library.db");
        let lib = Library::open_plain(&db_path).unwrap();
        let mut app = JizzApp::open(
            &egui::Context::default(),
            None,
            scripted_opts(&db_path),
            lib,
        )
        .unwrap();
        app.cfg.autolock_minutes = Some(1);
        app.autolock = vault_ui::AutoLock::new(Instant::now() - Duration::from_secs(3600));
        assert!(!app.idle_due(Instant::now()));
        assert_eq!(app.idle_deadline(Instant::now()), None);
    }

    #[test]
    fn boss_key_locks_only_when_the_option_is_on() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _p) = encrypted_app(dir.path());
        assert!(!app.cfg.boss_locks, "off by default");
        app.boss_key();
        assert!(!app.take_lock_request());
        app.run("app.vault.settings", json!({ "boss_locks": true }));
        assert!(app.cfg.boss_locks);
        app.boss_key();
        assert!(app.take_lock_request());
    }

    /// "Use this frame" needs a playing library video; "Automatic" goes
    /// back and asks the grid for the thumbnail again.
    #[test]
    fn the_thumbnail_frame_commands() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("library.db");
        let lib_dir = dir.path().join("lib");
        std::fs::create_dir(&lib_dir).unwrap();
        std::fs::write(lib_dir.join("v.webm"), b"a name is enough here").unwrap();
        {
            let mut db = Db::open(&db_path).unwrap();
            jizzcraft_core::scan::import_folder(&mut db, &lib_dir).unwrap();
            db.set_thumb_ms(1, Some(4200)).unwrap();
        }
        let lib = Library::open_plain(&db_path).unwrap();
        let mut app = JizzApp::open(
            &egui::Context::default(),
            None,
            scripted_opts(&db_path),
            lib,
        )
        .unwrap();
        let reg = Rc::clone(&app.registry);
        assert!(
            reg.run(&mut app, "media.thumb.here", json!({})).is_err(),
            "nothing is playing"
        );
        assert!(
            reg.run(&mut app, "media.thumb.auto", json!({})).is_err(),
            "nothing selected"
        );
        app.selected = Some(1);
        app.thumb_failed.insert(1);
        let gen0 = app.generation;
        reg.run(&mut app, "media.thumb.auto", json!({})).unwrap();
        assert_eq!(app.db.get(1).unwrap().unwrap().thumb_ms, None);
        assert!(!app.thumb_failed.contains(&1), "asked for again");
        assert!(app.generation > gen0, "the grid reloads");
    }

    /// The moved-folder flow without the folder dialog: count as a job, ask,
    /// then move as a job; the items keep their rating.
    #[test]
    fn a_moved_folder_is_counted_asked_and_moved_by_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("library.db");
        let old = dir.path().join("drive-a");
        std::fs::create_dir(&old).unwrap();
        for (i, n) in ["a.png", "b.png"].iter().enumerate() {
            image::RgbImage::from_pixel(8 + i as u32, 8, image::Rgb([9, 9, 9]))
                .save(old.join(n))
                .unwrap();
        }
        let old = jizzcraft_core::pathbytes::canonical(&old).unwrap();
        {
            let mut db = Db::open(&db_path).unwrap();
            jizzcraft_core::scan::import_folder(&mut db, &old).unwrap();
            db.set_rating(1, 5).unwrap();
        }
        let new = dir.path().join("drive-b");
        std::fs::rename(&old, &new).unwrap();
        let lib = Library::open_plain(&db_path).unwrap();
        let mut app = JizzApp::open(
            &egui::Context::default(),
            None,
            scripted_opts(&db_path),
            lib,
        )
        .unwrap();
        let wait = |app: &mut JizzApp, done: &dyn Fn(&JizzApp) -> bool| {
            let end = Instant::now() + Duration::from_secs(20);
            while !done(app) {
                assert!(Instant::now() < end, "the job never reported");
                app.poll_jobs();
                std::thread::sleep(Duration::from_millis(5));
            }
        };

        // The picker answered: a dry run, then the question.
        app.move_folder_picked(old.clone(), "drive-a".into(), Some(new.clone()));
        wait(&mut app, &|a| a.move_folder.is_some());
        assert_eq!(app.busy, 0);
        assert_eq!(
            app.db.folders().unwrap()[0].1,
            old,
            "a dry run moves nothing"
        );

        // "Move the items".
        app.run("library.move_root.apply", json!({ "from": old, "to": new }));
        wait(&mut app, &|a| a.busy == 0 && a.jobs_finished());
        let canon = jizzcraft_core::pathbytes::canonical(&new).unwrap();
        assert_eq!(app.db.folders().unwrap()[0].1, canon);
        let m = app.db.get(1).unwrap().unwrap();
        assert!(!m.missing && m.path.starts_with(&canon) && m.rating == 5);
        // A cancelled picker does nothing.
        app.move_folder = None;
        app.move_folder_picked(canon, String::new(), None);
        assert_eq!(app.busy, 0);
        assert!(app.move_folder.is_none());
    }

    #[test]
    fn vault_settings_command_clamps_and_updates() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _p) = encrypted_app(dir.path());
        assert_eq!(app.cfg.autolock_minutes(), 15);
        app.run("app.vault.settings", json!({ "autolock_minutes": 30 }));
        assert_eq!(app.cfg.autolock_minutes(), 30);
        app.run("app.vault.settings", json!({ "autolock_minutes": 0 }));
        assert_eq!(app.cfg.autolock_minutes(), 0);
        app.run("app.vault.settings", json!({ "autolock_minutes": 999_999 }));
        assert_eq!(app.cfg.autolock_minutes(), 24 * 60);
    }

    #[test]
    fn m3u8_export_asks_first_on_an_encrypted_library_only() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _p) = encrypted_app(dir.path());
        assert!(app.vault_ui.m3u_warn.is_none());
        app.org_export(7);
        assert_eq!(app.vault_ui.m3u_warn, Some(7), "warned, no dialog opened");
        assert!(app.jobs_finished());
    }

    #[test]
    fn clear_export_asks_first_on_an_encrypted_library() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _p) = encrypted_app(dir.path());
        assert!(app.vault_ui.export_warn.as_ref().is_none());
        app.run("meta.export", json!({}));
        let held = app.vault_ui.export_warn.as_ref().cloned().expect("warned");
        assert_eq!(held, ("meta.export", json!({})));
        assert!(app.jobs_finished(), "no job was started");
        assert!(app.vault_ui.dialog.is_none());
        // A scripted export with a destination is an explicit choice.
        let dest = dir.path().join("meta.json");
        app.vault_ui.export_warn = None;
        app.run("meta.export", json!({ "dest": dest }));
        assert!(app.vault_ui.export_warn.as_ref().is_none());
        for _ in 0..400 {
            if app.jobs_finished() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(app.jobs_finished());
    }

    #[test]
    fn the_one_toast_of_a_finished_conversion_has_no_name_or_path() {
        use crate::root::{ConvertKind, ConvertOutcome};
        let dir = tempfile::tempdir().unwrap();
        let (mut app, p) = encrypted_app(dir.path());
        app.conversion_finished(ConvertKind::Enable, ConvertOutcome::Done);
        assert_eq!(app.toasts.len(), 1);
        let t = &app.toasts[0].text;
        assert!(!t.contains(&p.to_string_lossy().to_string()));
        assert_eq!(
            t,
            vault_ui::finished_text(ConvertKind::Enable, ConvertOutcome::Done)
        );
    }

    #[test]
    fn a_plain_library_has_nothing_to_lock() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("library.db");
        let ctx = egui::Context::default();
        let lib = Library::open_plain(&db_path).unwrap();
        let mut app = JizzApp::open(&ctx, None, scripted_opts(&db_path), lib).unwrap();
        assert!(!app.vault_active());
        assert!(!app.lock_vault());
        assert!(!app.take_lock_request());
    }

    #[test]
    fn cache_prune_runs_once_a_day() {
        assert!(cache_prune_due(None, 1_000));
        assert!(!cache_prune_due(Some(1_000), 1_000 + 3_600));
        assert!(cache_prune_due(Some(1_000), 1_000 + 24 * 3_600));
        assert!(!cache_prune_due(Some(5_000), 1_000));
    }

    #[test]
    fn sizes_durations_and_dates_are_formatted_for_humans() {
        assert_eq!(fmt_size(0), "0 B");
        assert_eq!(fmt_size(1023), "1023 B");
        assert_eq!(fmt_size(1024), "1.0 KB");
        assert_eq!(fmt_size(1536), "1.5 KB");
        assert_eq!(fmt_size(5 * 1024 * 1024 * 1024), "5.0 GB");
        assert!(fmt_size(u64::MAX).ends_with("TB"));
        assert_eq!(fmt_duration(0), "00:00:00");
        assert_eq!(fmt_duration(61_000), "00:01:01");
        assert_eq!(fmt_duration(3_725_000), "01:02:05");
        assert_eq!(fmt_date(0), "1970-01-01");
        assert_eq!(fmt_date(951_782_400), "2000-02-29"); // leap day
        assert_eq!(fmt_date(1_700_000_000), "2023-11-14");
        assert_eq!(fmt_date(-86_400), "1969-12-31");
    }

    #[test]
    fn tabs_parse_case_insensitively_and_unknown_is_none() {
        assert_eq!(Tab::parse("Videos"), Some(Tab::Videos));
        assert_eq!(Tab::parse("FAVORITES"), Some(Tab::Favorites));
        assert_eq!(Tab::parse("nope"), None);
    }

    #[test]
    fn grid_moves_clamp_at_edges() {
        assert_eq!(move_index(None, 1, 0, 4, 10), Some(0));
        assert_eq!(move_index(Some(0), -1, 0, 4, 10), Some(0));
        assert_eq!(move_index(Some(9), 1, 0, 4, 10), Some(9));
        assert_eq!(move_index(Some(2), 0, 1, 4, 10), Some(6));
        assert_eq!(move_index(Some(8), 0, 1, 4, 10), Some(9));
        assert_eq!(move_index(Some(1), 0, -1, 4, 10), Some(0));
        assert_eq!(move_index(Some(0), 0, 1, 4, 0), None);
    }

    #[test]
    fn formats() {
        assert_eq!(fmt_duration(763_000), "00:12:43");
        assert_eq!(fmt_size(1536), "1.5 KB");
        assert_eq!(fmt_date(0), "1970-01-01");
        assert_eq!(fmt_date(1_760_000_000), "2025-10-09");
    }
}

#[cfg(test)]
mod keymap_tests {
    use super::*;

    /// Every command a key is bound to must exist in the registry the app uses.
    #[test]
    fn every_bound_command_is_registered() {
        let mut reg: Registry<JizzApp> = Registry::new();
        register_core::<JizzApp>(&mut reg);
        register_ui_commands(&mut reg);
        tools::register_tool_commands(&mut reg);
        move_folder::register(&mut reg);
        thumb_frame::register(&mut reg);
        settings::register(&mut reg);
        #[cfg(feature = "network")]
        {
            downloads::register(&mut reg);
            web_pages::register(&mut reg);
            browser::register(&mut reg);
            status_chip::register(&mut reg);
        }
        let missing: Vec<_> = crate::keys::KEYMAP
            .iter()
            .chain(crate::keys::TRIAGE_KEYMAP.iter())
            .chain(crate::keys::NETWORK_KEYMAP.iter())
            .filter(|b| !reg.has(b.cmd))
            .map(|b| (b.keys, b.cmd))
            .collect();
        assert!(
            missing.is_empty(),
            "keys bound to unknown commands: {missing:?}"
        );
    }

    /// The buttons that stand in for keys call registered commands with
    /// valid arguments, show the key the keyboard would use, and carry a
    /// description that every language translates.
    #[test]
    fn on_screen_buttons_match_their_keys() {
        use crate::keys::{Ctx, button_hint};
        let mut reg: Registry<JizzApp> = Registry::new();
        register_ui_commands(&mut reg);
        let translated = |s: &str| {
            use crate::lang::{de, es, fr, it, pt};
            [fr::TABLE, es::TABLE, de::TABLE, it::TABLE, pt::TABLE]
                .iter()
                .all(|t| t.iter().any(|(en, _)| *en == s))
        };
        for lh in [false, true] {
            for (label, cmd, args, doc) in LIBRARY_BUTTONS {
                assert!(reg.has(cmd), "{cmd} is not registered");
                assert!(serde_json::from_str::<Value>(args).unwrap().is_object());
                let b = button_hint(Ctx::Library, lh, cmd, args)
                    .unwrap_or_else(|| panic!("no library key for {cmd} {args}"));
                assert_eq!(b.doc, doc, "{cmd}: the menu shows the key's own text");
                assert!(translated(label), "{label} is not translated");
            }
            for (cmd, args, doc) in SLIDESHOW_BUTTONS {
                assert!(reg.has(cmd));
                let b = button_hint(Ctx::Viewer, lh, cmd, args)
                    .unwrap_or_else(|| panic!("no viewer key for {args}"));
                assert_eq!(b.doc, doc);
            }
            for (label, cmd) in TRIAGE_BUTTONS {
                assert!(reg.has(cmd), "{cmd} is not registered");
                assert!(button_hint(Ctx::Triage, lh, cmd, "{}").is_some(), "{cmd}");
                assert!(translated(label), "{label} is not translated");
            }
        }
        for s in ["Pause", "Resume", "Slideshow"] {
            assert!(translated(s), "{s} is not translated");
        }
    }
}
