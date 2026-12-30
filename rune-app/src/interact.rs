//! SONE's item interactions, as the React UI has them (TrackContextMenu, MediaContextMenu,
//! AddToPlaylistMenu, MoveToFolderMenu, CreatePlaylistModal, useFavorites, ToastContext):
//! - context menus for tracks and for albums, playlists, artists and mixes, opened by right-click
//!   at the pointer or by a "More options" button (anchored below it, right-aligned), with the
//!   Add to playlist and Move to folder submenus beside the item;
//! - favourites (Loved tracks, library albums, playlists and mixes, followed artists), loaded once
//!   and toggled optimistically, rolled back if the server refuses;
//! - share links (copied to the clipboard) and toasts.
//!
//! Labels, icons, order, conditions and toast texts follow the React components; where this port
//! differs it says so.
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use rune::{El, Side, TextEdit, Tx, col, el, row, spacer, text, text_input};
use rune_kit::headless::toast::{Toast as HeadlessToast, ToastRegion as HeadlessToastRegion};
use rune_kit::{Kit, Menu, MenuEntry, MenuItem, Placement, ToastEffect, ToastEvent, ToastPage, ToastStack};
use serde_json::{Value, json};
use sone_core::host::Manager;
use sone_core::AppState;
use sone_core::commands::library;

use crate::App;
use crate::controller::{self, Cmd};
use crate::data::{self, Key};
use crate::glyph::{G, glyph};
use crate::theme;
use crate::ui::{self, t, white};
use crate::views::{self, Page};

static VERSION: AtomicU64 = AtomicU64::new(0);

/// Bumps when favourites or menus change (main::poll redraws; the panes are keyed by it).
pub fn version() -> u64 {
    VERSION.load(Ordering::Relaxed)
}

fn bump() {
    VERSION.fetch_add(1, Ordering::Relaxed);
}

static TOAST_VERSION: AtomicU64 = AtomicU64::new(0);

/// Bumps when a toast comes or goes. Only the toast layer draws them, so main::poll redraws for
/// it without any pane rebuilding.
pub fn toast_version() -> u64 {
    TOAST_VERSION.load(Ordering::Relaxed)
}

fn bump_toasts() {
    TOAST_VERSION.fetch_add(1, Ordering::Relaxed);
}

fn state() -> sone_core::host::State<'static, AppState> {
    crate::host().state::<AppState>()
}

/// React clips titles in toasts: over 30 characters, the first 28 and an ellipsis.
fn clip(s: &str, max: usize) -> String {
    if s.chars().count() > max + 2 { format!("{}…", s.chars().take(max).collect::<String>()) } else { s.to_string() }
}

// ------------------------------------------------------------------ favourites

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fav {
    Track,
    Album,
    Playlist,
    Artist,
    Mix,
    Video,
}

#[derive(Default)]
struct Favs {
    tracks: HashSet<String>,
    albums: HashSet<String>,
    playlists: HashSet<String>,
    artists: HashSet<String>,
    mixes: HashSet<String>,
    videos: HashSet<String>,
}

impl Favs {
    fn set(&mut self, k: Fav) -> &mut HashSet<String> {
        match k {
            Fav::Track => &mut self.tracks,
            Fav::Album => &mut self.albums,
            Fav::Playlist => &mut self.playlists,
            Fav::Artist => &mut self.artists,
            Fav::Mix => &mut self.mixes,
            Fav::Video => &mut self.videos,
        }
    }
}

static FAVS: LazyLock<Mutex<Favs>> = LazyLock::new(Default::default);
static FAVS_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Load the account's favourite ids once (the React atoms behind every heart).
pub fn load_favorites_once() {
    // (never for user 0: the id is known once the saved sign-in has loaded)
    if data::user_id() == 0 || FAVS_REQUESTED.swap(true, Ordering::Relaxed) {
        return;
    }
    // AppInitializer: the unified favourite-ids endpoint (tracks, albums, artists, playlists),
    // then mixes and videos, which it doesn't cover. As background work (sched.rs): the
    // hearts fill in after the first screen.
    sone_core::host::async_runtime::spawn(async move {
        let u = data::user_id();
        let s = state;
        let (all, mx, videos) = tokio::join!(
            crate::sched::bg(None, library::get_all_favorite_ids(s(), u)),
            crate::sched::bg(None, library::get_favorite_mix_ids(s())),
            crate::sched::bg(None, library::get_favorite_video_ids(s(), u))
        );
        let set = |v: &Value| -> HashSet<String> {
            v.as_array().map(|a| a.iter().map(|x| x.as_str().map(str::to_string).unwrap_or_else(|| x.to_string())).collect()).unwrap_or_default()
        };
        let mut f = FAVS.lock().unwrap();
        if let Ok(v) = all.map(|a| serde_json::to_value(a).unwrap_or(Value::Null)) {
            f.tracks = set(&v["tracks"]);
            f.albums = set(&v["albums"]);
            f.artists = set(&v["artists"]);
            f.playlists = set(&v["playlists"]);
        }
        if let Ok(v) = mx { f.mixes = v.into_iter().collect() }
        if let Ok(v) = videos { f.videos = v.into_iter().map(|id| id.to_string()).collect() }
        drop(f);
        FAVS_LOADED.store(true, Ordering::Relaxed);
        favs_changed();
    });
}

/// The favourite sets changed: hearts redraw, and the controller re-pushes the MPRIS rating.
fn favs_changed() {
    bump();
    controller::send(Cmd::FavoritesChanged);
}

pub fn favorites_loaded() -> bool {
    FAVS_LOADED.load(Ordering::Relaxed)
}

/// Drop the account's favourite ids and recently used playlists (logging out); the next
/// sign-in loads its own.
pub fn reset_favorites() {
    *FAVS.lock().unwrap() = Favs::default();
    FAVS_LOADED.store(false, Ordering::Relaxed);
    FAVS_REQUESTED.store(false, Ordering::Relaxed);
    let mut recent = RECENT.lock().unwrap();
    if !recent.is_empty() {
        recent.clear();
        save_recent(&recent);
    }
    drop(recent);
    bump();
}
/// Fetch the favourite ids again at the next poll (Refresh: React reloads the app, which loads
/// them again). The hearts keep what they show until the new ids land.
pub fn reload_favorites() {
    FAVS_REQUESTED.store(false, Ordering::Relaxed);
}
static FAVS_LOADED: AtomicBool = AtomicBool::new(false);

/// A favourite changed outside the app (an MCP client): the heart shows it; nothing is sent.
pub fn set_fav(k: Fav, id: String, on: bool) {
    let changed = { let mut f = FAVS.lock().unwrap(); let set = f.set(k); if on { set.insert(id) } else { set.remove(&id) } };
    if changed { favs_changed(); }
}

pub fn is_fav(k: Fav, id: &str) -> bool {
    FAVS.lock().unwrap().set(k).contains(id)
}

/// Which toast a toggle shows (React shows none for hearts on rows, cards and headers).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Say {
    Nothing,
    /// TrackContextMenu: `Added "<t>" to Loved tracks`.
    Loved,
    /// The drawer's hearts: `Added to Loved tracks`.
    LovedShort,
    /// TrackContextMenu on a video in a playlist: `Added "<t>" to Loved videos`. (React's menu
    /// favourites a track with the video's id there; this port favourites the video.)
    LovedVideo,
    /// MediaContextMenu: `Added "<l>" to library`, or `Following "<l>"` for artists.
    Library,
}

/// Flip a favourite optimistically: the heart changes now, the server is told, and the change
/// is rolled back if it refuses (useFavorites.ts).
pub fn toggle_fav(k: Fav, id: String, label: String, say: Say) {
    let now_on = {
        let mut f = FAVS.lock().unwrap();
        let set = f.set(k);
        let on = !set.contains(&id);
        if on { set.insert(id.clone()); } else { set.remove(&id); }
        on
    };
    favs_changed();
    sone_core::host::async_runtime::spawn(async move {
        let u = data::user_id();
        let num = id.parse::<u64>().unwrap_or(0);
        let s = state;
        let res = match (k, now_on) {
            (Fav::Track, true) => library::add_favorite_track(s(), u, num).await,
            (Fav::Track, false) => library::remove_favorite_track(s(), u, num).await,
            (Fav::Album, true) => library::add_favorite_album(s(), u, num).await,
            (Fav::Album, false) => library::remove_favorite_album(s(), u, num).await,
            (Fav::Playlist, true) => library::add_favorite_playlist(s(), u, id.clone()).await,
            (Fav::Playlist, false) => library::remove_favorite_playlist(s(), u, id.clone()).await,
            (Fav::Artist, true) => library::add_favorite_artist(s(), u, num).await,
            (Fav::Artist, false) => library::remove_favorite_artist(s(), u, num).await,
            (Fav::Mix, true) => library::add_favorite_mix(s(), id.clone()).await,
            (Fav::Mix, false) => library::remove_favorite_mix(s(), id.clone()).await,
            (Fav::Video, true) => library::add_favorite_video(s(), u, num).await,
            (Fav::Video, false) => library::remove_favorite_video(s(), u, num).await,
        };
        let l = clip(&label, 28);
        match res {
            Ok(()) => {
                refresh_lists(k, &id, now_on);
                match (say, k, now_on) {
                    (Say::Loved, _, true) => toast(format!("Added \"{l}\" to Loved tracks"), Kind::Success),
                    (Say::Loved, _, false) => toast(format!("Removed \"{l}\" from Loved tracks"), Kind::Success),
                    (Say::LovedShort, _, true) => toast("Added to Loved tracks".into(), Kind::Success),
                    (Say::LovedShort, _, false) => toast("Removed from Loved tracks".into(), Kind::Success),
                    (Say::LovedVideo, _, true) => toast(format!("Added \"{l}\" to Loved videos"), Kind::Success),
                    (Say::LovedVideo, _, false) => toast(format!("Removed \"{l}\" from Loved videos"), Kind::Success),
                    (Say::Library, Fav::Artist, true) => toast(format!("Following \"{l}\""), Kind::Success),
                    (Say::Library, Fav::Artist, false) => toast(format!("Unfollowed \"{l}\""), Kind::Success),
                    (Say::Library, _, true) => toast(format!("Added \"{l}\" to library"), Kind::Success),
                    (Say::Library, _, false) => toast(format!("Removed \"{l}\" from library"), Kind::Success),
                    _ => {}
                }
            }
            Err(e) => {
                log::warn!("[interact] favourite {k:?} {id}: {e}");
                let mut f = FAVS.lock().unwrap();
                let set = f.set(k);
                if now_on { set.remove(&id); } else { set.insert(id.clone()); }
                drop(f);
                favs_changed();
                match say {
                    Say::Loved | Say::LovedShort => toast("Failed to update Loved tracks".into(), Kind::Error),
                    Say::LovedVideo => toast("Failed to update Loved videos".into(), Kind::Error),
                    Say::Library => toast("Failed to update library".into(), Kind::Error),
                    Say::Nothing => {}
                }
            }
        }
    });
}

/// The lists a favourite of kind `k` shows in, after the server took a change to `id` (React adds
/// to and removes from its caches, useFavorites.ts), patched in place so their paging keeps its
/// place (the sidebar's pagers among them):
/// - an addition goes into each loaded list of its kind that doesn't hold it yet, where the
///   list's first page puts it (`paged::add_in_place`);
/// - Loved Tracks, Loved Videos and the library's albums, artists and mixes hide what was
///   removed already (they filter by the favourite ids); the playlist lists don't filter, so a
///   playlist removed is taken out of them, and the playlist pickers are fetched again.
pub fn refresh_lists(k: Fav, id: &str, now_on: bool) {
    use crate::paged::{self, Lib, PKey};
    fn lib(l: Lib) -> impl Fn(&PKey) -> bool {
        move |key| matches!(key, PKey::Library { kind, .. } if *kind == l)
    }
    let loved = |key: &PKey| matches!(key, PKey::Loved { .. });
    let videos = |key: &PKey| *key == PKey::LovedVideos;
    match k {
        Fav::Track if now_on => paged::add_in_place(loved, id),
        Fav::Video if now_on => paged::add_in_place(videos, id),
        Fav::Album if now_on => {
            data::forget_entry(&Key::FavAlbums);
            paged::add_in_place(lib(Lib::Albums), id);
        }
        Fav::Artist if now_on => {
            data::forget_entry(&Key::FavArtists);
            paged::add_in_place(lib(Lib::Artists), id);
        }
        Fav::Mix if now_on => {
            data::forget_entry(&Key::FavMixes);
            paged::add_in_place(lib(Lib::Mixes), id);
        }
        Fav::Playlist => {
            if now_on {
                paged::add_in_place(lib(Lib::Playlists), id);
            } else {
                paged::remove_id(lib(Lib::Playlists), id);
            }
            data::forget(&Key::AllPlaylists);
            data::forget(&Key::FlattenedPlaylists);
        }
        _ => {}
    }
}

// ------------------------------------------------------------------ toasts

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Success,
    Error,
    Info,
}

#[derive(Clone)]
enum ToastAction {
    /// Re-add tracks the server skipped as duplicates ("Add anyway").
    AddAgain { playlist: String, label: String, ids: Vec<u64>, requested: usize },
    /// Open a web page (the update toast's "View release").
    OpenUrl(String),
}

#[derive(Clone)]
struct ToastData {
    msg: String,
    kind: Kind,
    action: Option<(String, ToastAction)>,
}

#[derive(Default)]
struct ToastStore {
    stack: ToastStack<ToastData>,
    hovered: bool,
    focused: bool,
}

impl ToastStore {
    fn sync_pause(&mut self, now: f64) -> Option<Duration> {
        let active = self.hovered || self.focused;
        if active {
            self.stack.step(ToastEvent::PointerOver { now });
            None
        } else {
            self.stack.step(ToastEvent::PointerLeft { now });
            self.stack.next_due().map(|due| Duration::from_secs_f64((due - now).max(0.0)))
        }
    }

    fn tick(&mut self, now: f64) -> (bool, Option<Duration>) {
        let fx = self.stack.step(ToastEvent::Tick { now });
        let closed = fx.into_iter().any(|e| matches!(e, ToastEffect::Closed(_)));
        if self.stack.entries().is_empty() {
            self.hovered = false;
            self.focused = false;
        }
        let next = self.stack.next_due().map(|due| Duration::from_secs_f64((due - now).max(0.0)));
        (closed, next)
    }

    fn dismiss(&mut self, id: u64, now: f64) {
        self.stack.step(ToastEvent::Dismissed { id: Some(id), now });
        if self.stack.entries().is_empty() {
            self.hovered = false;
            self.focused = false;
        } else if self.hovered || self.focused {
            // `ToastStack` auto-collapses on 2 -> 1 dismiss; keep the remaining toast paused
            // while the pointer or keyboard focus is still inside the toast region.
            self.sync_pause(now);
        }
    }
}

static TOAST_EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);
static TOASTS: LazyLock<Mutex<ToastStore>> = LazyLock::new(Default::default);

fn toast_now() -> f64 {
    TOAST_EPOCH.elapsed().as_secs_f64()
}

pub fn toast(msg: String, kind: Kind) {
    push_toast(msg, kind, Duration::from_millis(3000), None);
}

/// A toast that lasts `life`, with a button (label, url) opening a web page if given (the
/// update toast's "View release").
pub fn toast_long(msg: String, kind: Kind, life: Duration, link: Option<(&str, String)>) {
    push_toast(msg, kind, life, link.map(|(label, url)| (label.to_string(), ToastAction::OpenUrl(url))));
}

fn push_toast(msg: String, kind: Kind, life: Duration, action: Option<(String, ToastAction)>) {
    let key = format!("{kind:?}:{msg}:{}", action.as_ref().map_or("", |(l, _)| l.as_str()));
    let options = ToastData { msg, kind, action };
    TOASTS.lock().unwrap().stack.step(ToastEvent::Shown {
        key,
        options,
        secs: Some(life.as_secs_f64()),
        now: toast_now(),
    });
    bump_toasts();
}

/// The main window went off screen (`held`) or came back: delegates to `ToastStack`'s
/// `ToastPage::Hidden` / `ToastPage::Shown` so timers pause while off screen and resume with
/// their remaining duration on return.
pub fn hold_toasts(held: bool) {
    let page = if held { ToastPage::Hidden } else { ToastPage::Shown };
    TOASTS.lock().unwrap().stack.step(ToastEvent::Page { page, now: toast_now() });
    bump_toasts();
}

/// Has a screen reader say the new track ("Title by Artist", politely) once per track change:
/// not on every poll, not when repeat starts the same track again, and not for the track a
/// launch restores (nothing changed for the listener). Costs one lock per poll otherwise.
pub fn announce_track(tx: &mut Tx) {
    // None until the restored session is known; then the track announced last.
    static SAID: Mutex<Option<Option<u64>>> = Mutex::new(None);
    let (id, _) = controller::now_playing();
    let mut said = SAID.lock().unwrap();
    if *said == Some(id) {
        return;
    }
    let v = controller::view();
    if !v.auth_known {
        return;
    }
    let restored = said.is_none();
    *said = Some(id);
    if restored || id.is_none() || v.title.is_empty() {
        return;
    }
    let words = if v.artist.is_empty() { v.title } else { format!("{} by {}", v.title, v.artist) };
    tx.announce(words, rune::LiveRegion::Polite);
}

/// Drop expired toasts via `ToastStack`; returns how long until the next toast expires (for the
/// poll's wake). Returns `None` while paused by hover, focus, or `ToastPage::Hidden`.
pub fn toast_tick() -> Option<Duration> {
    let (closed, next) = TOASTS.lock().unwrap().tick(toast_now());
    if closed {
        bump_toasts();
    }
    next
}

fn dismiss_toast(id: u64) {
    TOASTS.lock().unwrap().dismiss(id, toast_now());
    bump_toasts();
}

fn set_toast_hover(inside: bool, tx: &mut Tx) {
    let mut store = TOASTS.lock().unwrap();
    if store.hovered == inside {
        tx.live_only();
        return;
    }
    store.hovered = inside;
    if let Some(next) = store.sync_pause(toast_now()) {
        tx.wake_after(next.min(Duration::from_millis(200)));
    }
    tx.live_only();
}

fn set_toast_focus(within: bool, tx: &mut Tx) {
    let mut store = TOASTS.lock().unwrap();
    if store.focused == within {
        tx.live_only();
        return;
    }
    store.focused = within;
    if let Some(next) = store.sync_pause(toast_now()) {
        tx.wake_after(next.min(Duration::from_millis(200)));
    }
    tx.live_only();
}

/// The toast stack, bottom-centre above the player bar (ToastContext: newest at the bottom),
/// backed by `rune_headless::toast` (`ToastStack`, `Toast`, `ToastRegion`) with SONE's frosted
/// glass surface and hover/focus-within timer pause.
pub fn toast_layer() -> Option<El> {
    let store = TOASTS.lock().unwrap();
    let entries = store.stack.entries();
    if entries.is_empty() {
        return None;
    }
    let mut items = Vec::with_capacity(entries.len());
    for entry in entries {
        let toast = &entry.options;
        let (dot_bg, dot) = match toast.kind {
            Kind::Success => (theme::success(), G::Check),
            Kind::Error => (theme::danger(), G::Close),
            Kind::Info => (white(0.25), G::Check),
        };
        let id = entry.id;
        let mut r = theme::overlay_surface(row().gap(10.0).px(14.0).h(40.0).items_center(), theme::Overlay::Toast)
            .child(el().size(18.0, 18.0).radius(9.0).fill(dot_bg).items_center().justify_center().child(glyph(dot, 12.0, white(0.98))))
            .child(text(toast.msg.clone()).font(t(13.0, 500.0)).color(white(0.92)).a11y_hidden());
        if let Some((label, action)) = &toast.action {
            let a = action.clone();
            r = r.child(
                theme::focusable(row().key(format!("toast-{id}-act")).role("button").label(label.as_str())).px(6.0).h(26.0).radius(theme::inset_radius(7.0)).items_center().hover(white(0.08)).cursor(rune::Cursor::Pointer)
                    .on_press(move |_: &mut App| {
                        dismiss_toast(id);
                        run_toast_action(a.clone());
                    })
                    .child(text(label.clone()).font(t(13.0, 650.0)).color(theme::accent()).a11y_hidden()),
            );
        }
        r = r.child(
            theme::focusable(row().key(format!("toast-{id}-x")).role("button").label("Dismiss")).size(22.0, 22.0).radius(11.0).items_center().justify_center().hover(white(0.08)).cursor(rune::Cursor::Pointer)
                .on_press(move |_: &mut App| dismiss_toast(id))
                .child(glyph(G::Close, 14.0, white(0.55))),
        );
        let role = if toast.kind == Kind::Error { "alert" } else { "status" };
        items.push(
            HeadlessToast::new(format!("toast-{id}"))
                .role(role)
                .label(&toast.msg)
                .content(r)
                .build(),
        );
    }
    drop(store);
    let region = HeadlessToastRegion::new()
        .gap(8.0)
        .on_hover_change(|_: &mut App, inside, tx| set_toast_hover(inside, tx))
        .on_focus_within_change(|_: &mut App, within, tx| set_toast_focus(within, tx))
        .toasts(items)
        .build()
        .items_center();
    Some(row().pin(Some(0.0), None, Some(0.0), Some(104.0)).justify_center().hover_passes_below().child(region))
}

fn run_toast_action(a: ToastAction) {
    match a {
        ToastAction::AddAgain { playlist, label, ids, requested } => add_to_playlist(playlist, label, ids, Some(requested)),
        ToastAction::OpenUrl(url) => crate::views::open_url(&url),
    }
}

// ------------------------------------------------------------------ menus

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Media {
    Album,
    Playlist,
    Artist,
    Mix,
}

impl Media {
    pub fn of(item: &Value) -> Option<Media> {
        match data::kind(item).as_str() {
            "ALBUM" => Some(Media::Album),
            "PLAYLIST" | "USER_PLAYLIST" => Some(Media::Playlist),
            "ARTIST" => Some(Media::Artist),
            "MIX" => Some(Media::Mix),
            _ => {
                let d = data::data(item);
                if d.get("uuid").is_some() { Some(Media::Playlist) } else if d["mixType"].is_string() { Some(Media::Mix) } else { None }
            }
        }
    }
}

/// A track's canonical 0-based place in the user's own playlist, preserved across filtering
/// and sorting, for "Remove from playlist".
#[derive(Clone, Debug)]
pub struct InPlaylist {
    pub uuid: String,
    pub index: usize,
}

#[derive(Clone, Debug)]
pub enum Target {
    Track { track: Value, playlist: Option<InPlaylist> },
    Media { item: Value, kind: Media },
}

#[derive(Clone, Debug)]
pub enum Anchor {
    /// Right-click: the menu's top-left at the pointer, flipping up when it doesn't fit.
    Point(f32, f32),
    /// A "More options" button (its element key): below it, right-aligned, 4 pt away.
    Below(String),
}

#[derive(Clone, Debug)]
pub enum Sub {
    /// Beside the menu's "Add to playlist" item, or standalone under a track row's "+" button.
    AddToPlaylist { ids: Vec<u64>, all: bool, query: TextEdit },
    /// Move to folder (library.rs): `all` shows every folder, found by `query`.
    MoveToFolder { uuid: String, label: String, all: bool, query: TextEdit },
    /// Go to artist's list of the track's artists (beside the menu's "Go to artist").
    Artists,
}

#[derive(Clone, Debug)]
pub struct Ctx {
    pub target: Target,
    pub anchor: Anchor,
    pub sub: Option<Sub>,
    pub confirm_delete: bool,
    /// False when only the submenu shows (a row's "+" opens the playlist picker by itself).
    pub menu: bool,
}

/// Which submenu an item opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Which {
    Add,
    Move,
    /// Go to artist, on a track with several artists.
    Artist,
}

/// The create-playlist dialog (CreatePlaylistModal), with the tracks to add once it exists.
#[derive(Clone, Debug)]
pub struct Create {
    pub title: TextEdit,
    pub desc: TextEdit,
    pub public: bool,
    pub ids: Vec<u64>,
    pub saving: bool,
    /// The last save failed (shown in the dialog).
    pub error: Option<String>,
}

impl Create {
    /// A new, empty dialog that adds `ids` to the playlist it makes.
    pub fn new(ids: Vec<u64>) -> Create {
        Create { title: TextEdit::new(""), desc: TextEdit::new(""), public: false, ids, saving: false, error: None }
    }
}

/// Counts the menus opened, so an async result for one menu never lands in a later one.
static MENU_GEN: AtomicU64 = AtomicU64::new(0);

fn new_menu() -> u64 {
    MENU_GEN.fetch_add(1, Ordering::Relaxed) + 1
}

pub fn open_track(s: &mut App, track: Value, playlist: Option<InPlaylist>, anchor: Anchor) {
    new_menu();
    s.nav.ctx = Some(Ctx { target: Target::Track { track, playlist }, anchor, sub: None, confirm_delete: false, menu: true });
}

pub fn open_media(s: &mut App, item: Value, anchor: Anchor) {
    if let Some(kind) = Media::of(&item) {
        new_menu();
        s.nav.ctx = Some(Ctx { target: Target::Media { item, kind }, anchor, sub: None, confirm_delete: false, menu: true });
    }
}

/// A track row's "+": the playlist picker alone, under the button (TrackList: no submenu offset).
pub fn open_add_below(s: &mut App, track: Value, button_key: String) {
    let id = track_id(&track);
    new_menu();
    s.nav.ctx = Some(Ctx {
        target: Target::Track { track, playlist: None },
        anchor: Anchor::Below(button_key),
        sub: Some(Sub::AddToPlaylist { ids: vec![id], all: false, query: TextEdit::new("") }),
        confirm_delete: false,
        menu: false,
    });
    data::want(Key::AllPlaylists);
}

/// Escape: the submenu first, then the menu (dismissStack: a context menu is the top layer).
pub fn on_escape(s: &mut App) -> bool {
    if s.nav.create.is_some() {
        s.nav.create = None;
        return true;
    }
    match &mut s.nav.ctx {
        Some(c) if c.confirm_delete => c.confirm_delete = false,
        Some(c) if c.sub.is_some() && c.menu => c.sub = None,
        Some(_) => s.nav.ctx = None,
        None => return false,
    }
    true
}

fn close(s: &mut App) {
    s.nav.ctx = None;
}

/// Mounts a [`rune_kit::Menu`] overlay positioned according to `anchor`:
/// - `Anchor::Point(x, y)` uses `Menu::at` / `context_menu` point anchoring (flipping inside the
///   window with no dummy anchor element in SONE).
/// - `Anchor::Below(key)` anchors the built menu surface directly below `key` (`Align::End`) and
///   returns keyboard focus to `key` on close.
pub(crate) fn mount_menu(menu: Menu, anchor: &Anchor, gutter: f32, kit: &Kit, layer: &mut Vec<El>) {
    match anchor {
        Anchor::Point(x, y) => {
            menu.at(*x, *y).open(true).build_overlay(kit, layer);
        }
        Anchor::Below(key) => {
            let start = layer.len();
            menu.placement(Placement::BottomEnd)
                .gutter(gutter)
                .focus_return(key.clone())
                .open(true)
                .build_overlay(kit, layer);
            if let Some(surface) = layer[start..].iter_mut().find(|e| e.key_ref().is_some_and(|k| k.ends_with("-menu"))) {
                let s = std::mem::replace(surface, el());
                *surface = s.anchored_fit(key.clone(), Side::Bottom, rune::Align::End, gutter);
            }
        }
    }
}

fn mi(key: &str, label: &str, g: G, accent: bool, enabled: bool, on: impl Fn(&mut App, &mut Tx) + 'static) -> MenuItem {
    let mut item = MenuItem::new(label).key(key);
    item = if accent {
        item.lead(glyph(g, 16.0, theme::accent()))
    } else {
        item.icon(crate::glyph::lucide(g))
    };
    if enabled {
        item.on_select_tx(on)
    } else {
        item.aria_disabled(true)
    }
}

fn mi_danger(key: &str, label: &str, on: impl Fn(&mut App, &mut Tx) + 'static) -> MenuItem {
    MenuItem::new(label)
        .key(key)
        .icon(crate::glyph::lucide(G::Trash))
        .danger(true)
        .on_select_tx(on)
}

fn mi_sub(key: &str, label: &str, g: G, entries: Vec<MenuEntry>, open: bool, min_width: f32, which: Which) -> MenuItem {
    MenuItem::new(label)
        .key(key)
        .icon(crate::glyph::lucide(g))
        .submenu(entries, open)
        .submenu_min_width(min_width)
        .submenu_gutter(4.0)
        .on_submenu(move |s: &mut App, next_open: bool| set_sub(s, which, next_open))
}

fn track_id(t: &Value) -> u64 {
    data::data(t)["id"].as_u64().unwrap_or(0)
}

fn title_of(v: &Value) -> String {
    data::name(v)
}

fn media_id(item: &Value, kind: Media) -> String {
    let d = data::data(item);
    match kind {
        Media::Playlist => d["uuid"].as_str().unwrap_or("").to_string(),
        Media::Mix => d["id"].as_str().map(str::to_string).unwrap_or_else(|| d["id"].to_string()),
        _ => d["id"].as_u64().map(|i| i.to_string()).unwrap_or_default(),
    }
}

fn share_url(kind: &str, id: &str) -> String {
    match kind {
        "track" => format!("https://tidal.com/track/{id}/u"),
        k => format!("https://tidal.com/{k}/{id}"),
    }
}

fn share(tx: &mut Tx, url: String) {
    tx.copy_rich(rune::ClipboardContent::new(url));
    toast("Copied share link to clipboard".into(), Kind::Success);
}

fn own_playlist(item: &Value) -> bool {
    let d = data::data(item);
    let me = data::user_id();
    me != 0 && d["creator"]["id"].as_u64() == Some(me)
}

/// The open menu, its submenu and dialogs, above everything (portalled, as MenuPortal).
pub fn overlay(s: &App) -> Vec<El> {
    let mut out = vec![];
    if let Some(c) = &s.nav.ctx {
        if c.confirm_delete {
            out.push(confirm_delete(c));
        } else {
            let kit = theme::current_kit();
            if c.menu {
                let menu = match &c.target {
                    Target::Track { track, playlist } => track_menu(track, playlist.as_ref(), c, &s.nav.page),
                    Target::Media { item, kind } => media_menu(s, item, *kind, c),
                };
                mount_menu(menu, &c.anchor, 4.0, &kit, &mut out);
            } else if let Some(Sub::AddToPlaylist { ids, all, query }) = &c.sub {
                let mut m = Menu::new("ctx-add-only")
                    .label("Add to playlist")
                    .min_width(300.0)
                    .on_close(close);
                for entry in add_submenu_entries(ids, *all, query) {
                    m = match entry {
                        MenuEntry::Item(i) => m.item(*i),
                        MenuEntry::Separator => m.separator(),
                        MenuEntry::Label(l) => m.group_label(l),
                        MenuEntry::Custom(e) => m.custom(e),
                    };
                }
                mount_menu(m, &c.anchor, 6.0, &kit, &mut out);
            }
        }
    }
    if let Some(cr) = &s.nav.create {
        out.push(create_modal(cr));
    }
    out
}

fn track_menu(track: &Value, playlist: Option<&InPlaylist>, c: &Ctx, page: &Page) -> Menu {
    let id = track_id(track);
    let title = title_of(track);
    let d = data::data(track);
    // A playlist can hold music videos (`itemType: "video"`): they're never stream-gated, they
    // queue as the item itself (there's no track to fetch by that id), favourite as videos,
    // have no track radio and share as a video.
    let video = d["itemType"].as_str() == Some("video");
    // TrackContextMenu: Play next and Add to queue are off for a track that can't stream now
    // (isTrackUnavailable, a release date to come included) or that the content filter blocks.
    let ok = !crate::content::unavailable(d) && !crate::content::blocked(d);
    let fav = if video { Fav::Video } else { Fav::Track };
    let loved = is_fav(fav, &id.to_string());
    let t1 = title.clone();
    let t2 = title.clone();
    let t3 = title.clone();
    let (item1, item2) = (d.clone(), d.clone());
    let love_label = match (video, loved) {
        (false, true) => "Remove from Loved tracks",
        (false, false) => "Add to Loved tracks",
        (true, true) => "Remove from Loved videos",
        (true, false) => "Add to Loved videos",
    };
    let (add_entries, add_open) = match &c.sub {
        Some(Sub::AddToPlaylist { ids, all, query }) => (add_submenu_entries(ids, *all, query), true),
        _ => (Vec::new(), false),
    };
    let mut m = Menu::new("ctx")
        .label("Track options")
        .min_width(240.0)
        .on_close(close)
        .item(mi("ctx-next", "Play next", G::ListEnd, false, ok, move |s, _| {
            queue_track(item1.clone(), true);
            toast(format!("\"{}\" will play next", clip(&t1, 28)), Kind::Success);
            close(s);
        }))
        .item(mi("ctx-queue", "Add to play queue", G::ListPlus, false, ok, move |s, _| {
            queue_track(item2.clone(), false);
            toast(format!("Added \"{}\" to queue", clip(&t2, 28)), Kind::Success);
            close(s);
        }))
        .separator()
        .item(mi_sub("ctx-add", "Add to playlist", G::List, add_entries, add_open, 300.0, Which::Add))
        .item(mi("ctx-love", love_label, if loved { G::HeartFilled } else { G::Heart }, loved, true, move |s, _| {
            toggle_fav(fav, id.to_string(), t3.clone(), if video { Say::LovedVideo } else { Say::Loved });
            close(s);
        }));
    // Track radio: hidden when the track says it has none (React: `mixes` without TRACK_MIX),
    // and for videos.
    let mix = d["mixes"]["TRACK_MIX"].as_str().map(str::to_string);
    let has_mixes = d["mixes"].is_object();
    let radio = !video && (mix.is_some() || !has_mixes);
    // Go to album, Go to artist (TIDAL's menu has them; React SONE's doesn't) and Go to track radio,
    // in one group. Go to artist: one artist, their page; several, a submenu of them.
    let artists = menu_artists(d, page);
    let album = d["album"]["id"].as_u64().filter(|a| *page != Page::Album(*a));
    if radio || album.is_some() || !artists.is_empty() {
        m = m.separator();
    }
    let radio_el = if radio {
        let (t4, artist) = (title.clone(), data::artist_of(track));
        Some(mi("ctx-radio", "Go to track radio", G::Radio, false, true, move |s, _| {
            close(s);
            match &mix {
                Some(mid) => go_radio(s, mid.clone(), &t4, &artist),
                None => {
                    // React fetches the track for its mixes first; this port asks the same.
                    let (t5, a5) = (t4.clone(), artist.clone());
                    sone_core::host::async_runtime::spawn(async move {
                        let found = sone_core::commands::metadata::get_track(state(), id).await.ok()
                            .and_then(|t| t["mixes"]["TRACK_MIX"].as_str().map(str::to_string));
                        match found {
                            Some(mid) => {
                                *PENDING_NAV.lock().unwrap() = Some(Page::Mix(mid, format!("{t5} Radio"), format!("Based on {a5}")));
                                bump();
                            }
                            None => toast("Track radio unavailable".into(), Kind::Info),
                        }
                    });
                }
            }
        }))
    } else {
        None
    };
    // Go to album (also beyond the original): not on that album's own page, where it would go
    // nowhere, and only when the track (or video) names its album.
    if let Some(aid) = album {
        m = m.item(mi("ctx-album", "Go to album", G::Disc, false, true, move |s, _| {
            close(s);
            views::go(s, Page::Album(aid));
        }));
    }
    match artists.as_slice() {
        [] => {}
        [(_, aid)] => {
            let aid = *aid;
            m = m.item(mi("ctx-artist", "Go to artist", G::User, false, true, move |s, _| {
                close(s);
                views::go(s, Page::Artist(aid));
            }));
        }
        _ => {
            let artists_open = matches!(c.sub, Some(Sub::Artists));
            let entries = if artists_open { artist_submenu_entries(&artists) } else { Vec::new() };
            m = m.item(mi_sub("ctx-artist", "Go to artist", G::User, entries, artists_open, 220.0, Which::Artist));
        }
    }
    if let Some(r) = radio_el {
        m = m.item(r);
    }
    m = m.separator().item(mi("ctx-share", "Share", G::Link, false, true, move |s, tx| {
        share(tx, share_url(if video { "video" } else { "track" }, &id.to_string()));
        close(s);
    }));
    if let Some(p) = playlist {
        let (p, t6) = (p.clone(), title.clone());
        m = m.separator().item(mi_danger("ctx-remove", "Remove from playlist", move |s, _| {
            close(s);
            remove_from_playlist(p.clone(), t6.clone());
        }));
    }
    m
}

/// The album source a queued track plays from (TrackContextMenu's trackSource).
fn album_source(t: &Value) -> Option<Value> {
    let a = &t["album"];
    a["id"].is_number().then(|| json!({"type": "album", "id": a["id"], "name": a["title"], "image": a["cover"]}))
}

/// TrackContextMenu's Play next / Add to queue: the track as the menu has it, tagged with its
/// album. A track the menu knows only by id and title (the player bar's, a search hit) is
/// fetched first; a playlist's video queues as itself.
fn queue_track(t: Value, next: bool) {
    let video = t["itemType"].as_str() == Some("video");
    if video || t["duration"].is_number() {
        let source = if video { None } else { album_source(&t) };
        controller::send(Cmd::QueueTracks { tracks: vec![t], source, next });
        return;
    }
    let id = track_id(&t);
    sone_core::host::async_runtime::spawn(async move {
        match sone_core::commands::metadata::get_track(state(), id).await.ok().and_then(|t| serde_json::to_value(t).ok()) {
            Some(full) => {
                let source = album_source(&full);
                controller::send(Cmd::QueueTracks { tracks: vec![full], source, next });
            }
            None => toast("Couldn't load tracks".into(), Kind::Error),
        }
    });
}

/// Remove from playlist: the row leaves its list at once (React's optimistic removal), then the
/// server is told by the item's canonical 0-based `index` (exact even for a duplicate song in a
/// filtered or sorted view); the playlist's details catch up after, and a failure brings the
/// list back as the server has it.
fn remove_from_playlist(p: InPlaylist, title: String) {
    use crate::paged::{self, PKey};
    let uuid = p.uuid;
    let index = p.index;
    paged::remove_where(|k| matches!(k, PKey::Playlist(u) if *u == uuid), |i, _| i == index);
    sone_core::host::async_runtime::spawn(async move {
        match library::remove_track_from_playlist(state(), uuid.clone(), index as u32).await {
            Ok(()) => {
                data::refresh_entry(&Key::Playlist(uuid));
                toast(format!("Removed \"{}\" from playlist", clip(&title, 28)), Kind::Success);
            }
            Err(_) => {
                paged::forget_where(|k| matches!(k, PKey::Playlist(u) if *u == uuid));
                data::forget(&Key::Playlist(uuid));
                toast("Failed to remove track".into(), Kind::Error);
            }
        }
    });
}

/// A track's (or video's) artists that have a page: (name, id), in credit order, each once.
/// The artists a track menu's "Go to artist" offers on `page`: the track's, less the artist
/// whose page it is (going there would go nowhere, as "Go to album" on its album's page).
fn menu_artists(d: &Value, page: &Page) -> Vec<(String, u64)> {
    let mut out = track_artists(d);
    if let Page::Artist(here) = page {
        out.retain(|(_, id)| id != here);
    }
    out
}

fn track_artists(d: &Value) -> Vec<(String, u64)> {
    let list = d["artists"].as_array().filter(|a| !a.is_empty()).cloned().unwrap_or_else(|| vec![d["artist"].clone()]);
    let mut out: Vec<(String, u64)> = vec![];
    for a in &list {
        if let (Some(name), Some(id)) = (a["name"].as_str(), a["id"].as_u64().filter(|i| *i != 0))
            && !out.iter().any(|(_, x)| *x == id)
        {
            out.push((name.to_string(), id));
        }
    }
    out
}

/// Go to artist's submenu entries: each artist by name, opening their page.
fn artist_submenu_entries(artists: &[(String, u64)]) -> Vec<MenuEntry> {
    artists
        .iter()
        .enumerate()
        .map(|(i, (name, aid))| {
            let aid = *aid;
            MenuEntry::item(
                MenuItem::new(name.clone())
                    .key(format!("ctx-artist-{i}"))
                    .icon(crate::glyph::lucide(G::User))
                    .on_select(move |s: &mut App| {
                        close(s);
                        views::go(s, Page::Artist(aid));
                    }),
            )
        })
        .collect()
}

static PENDING_NAV: LazyLock<Mutex<Option<Page>>> = LazyLock::new(Default::default);

/// A page an async action wants to show (track radio found after a fetch).
pub fn take_pending_nav() -> Option<Page> {
    PENDING_NAV.lock().unwrap().take()
}

fn go_radio(s: &mut App, mix: String, title: &str, artist: &str) {
    views::go(s, Page::Mix(mix, format!("{title} Radio"), format!("Based on {artist}")));
}

fn media_menu(s: &App, item: &Value, kind: Media, c: &Ctx) -> Menu {
    let id = media_id(item, kind);
    let label = title_of(item);
    let it = item.clone();
    let (l1, l2, l3) = (label.clone(), label.clone(), label.clone());
    let (i1, i2, i3) = (it.clone(), it.clone(), it.clone());
    let (add_entries, add_open) = match &c.sub {
        Some(Sub::AddToPlaylist { ids, all, query }) => (add_submenu_entries(ids, *all, query), true),
        _ => (Vec::new(), false),
    };
    let mut m = Menu::new("ctx")
        .label("Media options")
        .min_width(240.0)
        .on_close(close)
        .item(mi("ctx-playnow", "Play now", G::Play, false, true, move |s, _| {
            play_media(&i1, kind);
            toast(format!("Now playing \"{}\"", clip(&l1, 28)), Kind::Success);
            close(s);
        }))
        .item(mi("ctx-next", "Play next", G::ListEnd, false, true, move |s, _| {
            close(s);
            queue_media(i2.clone(), kind, true, format!("\"{}\" will play next", clip(&l2, 28)), "Failed to play next");
        }))
        .item(mi("ctx-queue", "Add to play queue", G::ListPlus, false, true, move |s, _| {
            close(s);
            queue_media(i3.clone(), kind, false, format!("Added \"{}\" to queue", clip(&l3, 28)), "Failed to add to queue");
        }))
        .separator();
    // (a spinner in place of its icon while the item's tracks are fetched for it)
    let busy = fetching_ids();
    m = m.item(mi_sub("ctx-add", "Add to playlist", if busy { G::Loader } else { G::List }, add_entries, add_open, 300.0, Which::Add));
    if kind == Media::Playlist {
        let (move_entries, move_open) = match &c.sub {
            Some(Sub::MoveToFolder { uuid, label, all, query }) => (crate::library::move_submenu_entries(s, uuid, label, *all, query), true),
            _ => (Vec::new(), false),
        };
        m = m.item(mi_sub("ctx-move", "Move to folder", G::FolderInput, move_entries, move_open, 300.0, Which::Move));
    }
    let fav_kind = match kind {
        Media::Album => Fav::Album,
        Media::Playlist => Fav::Playlist,
        Media::Artist => Fav::Artist,
        Media::Mix => Fav::Mix,
    };
    let on = is_fav(fav_kind, &id);
    let (lab, g) = match (kind, on) {
        (Media::Artist, false) => ("Follow artist", G::UserPlus),
        (Media::Artist, true) => ("Unfollow artist", G::UserCheck),
        (_, false) => ("Add to my library", G::Heart),
        (_, true) => ("Remove from my library", G::HeartFilled),
    };
    let (id5, l5) = (id.clone(), label.clone());
    m = m.separator().item(mi("ctx-library", lab, g, on, true, move |s, _| {
        toggle_fav(fav_kind, id5.clone(), l5.clone(), Say::Library);
        close(s);
    }));
    let path = match kind {
        Media::Album => "album",
        Media::Playlist => "playlist",
        Media::Artist => "artist",
        Media::Mix => "mix",
    };
    let url = share_url(path, &id);
    m = m.separator().item(mi("ctx-share", "Share", G::Link, false, true, move |s, tx| {
        share(tx, url.clone());
        close(s);
    }));
    if kind == Media::Playlist && own_playlist(item) {
        m = m.separator().item(mi_danger("ctx-delete", "Delete playlist", |s, _| {
            if let Some(c) = &mut s.nav.ctx {
                c.confirm_delete = true;
            }
        }));
    }
    m
}

/// A media item's track ids for the Add to playlist submenu, fetched for the menu `menu_no`
/// (AddToPlaylistMenu's playlistTrackIds): `None` while the fetch runs, then the ids, which the
/// next poll opens the submenu with if that menu is still the one open.
#[derive(Default)]
struct SubIds {
    menu_no: u64,
    ids: Option<Vec<u64>>,
    /// The ids arrived and the submenu hasn't opened with them yet.
    pending: bool,
}

static SUB_IDS: LazyLock<Mutex<SubIds>> = LazyLock::new(Default::default);

/// The open menu's track ids are being fetched for its Add to playlist (its item shows a spinner).
fn fetching_ids() -> bool {
    let s = SUB_IDS.lock().unwrap();
    s.menu_no == MENU_GEN.load(Ordering::Relaxed) && s.ids.is_none()
}

/// Apply an async result to the open menu: the Add to playlist submenu once a media item's
/// track ids are in, or a page to go to.
pub fn apply_pending(s: &mut App) {
    let ids = {
        let mut sub = SUB_IDS.lock().unwrap();
        let ours = sub.menu_no == MENU_GEN.load(Ordering::Relaxed) && s.nav.ctx.as_ref().is_some_and(|c| matches!(c.target, Target::Media { .. }));
        match (std::mem::take(&mut sub.pending), &sub.ids) {
            (true, Some(ids)) if ours => Some(ids.clone()),
            _ => None,
        }
    };
    if let Some(ids) = ids {
        open_add(s, ids);
    }
    if let Some(p) = take_pending_nav() {
        views::go(s, p);
    }
}

fn open_add(s: &mut App, ids: Vec<u64>) {
    if let Some(c) = &mut s.nav.ctx
        && !matches!(c.sub, Some(Sub::AddToPlaylist { .. }))
    {
        c.sub = Some(Sub::AddToPlaylist { ids, all: false, query: TextEdit::new("") });
    }
    data::want(Key::AllPlaylists);
}

pub fn play_media(item: &Value, kind: Media) {
    let d = data::data(item);
    let title = data::name(item);
    match kind {
        Media::Album => views::play_feed_item("album", d["id"].clone(), &title),
        Media::Playlist => views::play_feed_item("playlist", d["uuid"].clone(), &title),
        Media::Mix => views::play_feed_item("mix", d["id"].clone(), &title),
        Media::Artist => {
            if let Some(id) = d["id"].as_u64() {
                controller::send(Cmd::PlayArtist { id, name: title, shuffle: false });
            }
        }
    }
}

/// The tracks (or a playlist's videos) in a page's list, as the queue takes them.
fn tracks_in(v: &Value) -> Vec<Value> {
    v.as_array().map(|a| a.iter().map(crate::paged::track_of).filter(|t| t["id"].is_number()).collect()).unwrap_or_default()
}

/// All of a media item's tracks (React fetchMediaTracks): an album's, a playlist's (every page
/// of it, not the first hundred), an artist's top tracks, a mix's. One request, or one per page
/// of a playlist; never one per track.
async fn media_tracks(item: &Value, kind: Media) -> Option<Vec<Value>> {
    let d = data::data(item);
    let v = match kind {
        Media::Album => data::get(Key::Album(d["id"].as_u64()?)).await.ok().map(|p| tracks_in(&p["page"]["tracks"])),
        Media::Playlist => crate::paged::fetch_all(&crate::paged::PKey::Playlist(d["uuid"].as_str()?.to_string())).await.ok().map(|items| tracks_in(&Value::Array(items))),
        Media::Artist => data::get(Key::ArtistTopTracks(d["id"].as_u64()?)).await.ok().map(|p| {
            let a = tracks_in(&p["items"]);
            if a.is_empty() { tracks_in(&p) } else { a }
        }),
        Media::Mix => {
            let mid = d["id"].as_str().map(str::to_string).unwrap_or_else(|| d["id"].to_string());
            data::get(Key::Mix(mid)).await.ok().map(|p| {
                let a = tracks_in(&p["tracks"]);
                if a.is_empty() { tracks_in(&p["items"]) } else { a }
            })
        }
    };
    v
}

/// All of a media item's track ids, for Add to playlist.
async fn media_track_ids(item: &Value, kind: Media) -> Option<Vec<u64>> {
    media_tracks(item, kind).await.map(|t| t.iter().filter_map(|t| t["id"].as_u64()).collect())
}

/// The collection a media item's queued tracks play from (MediaContextMenu's manualSource);
/// an artist's have none.
fn media_source(item: &Value, kind: Media) -> Option<Value> {
    let d = data::data(item);
    let name = data::name(item);
    match kind {
        Media::Album => Some(json!({"type": "album", "id": d["id"], "name": name, "image": d["cover"]})),
        Media::Playlist => Some(json!({"type": "playlist", "id": d["uuid"], "name": name, "image": d["squareImage"].as_str().or(d["image"].as_str())})),
        Media::Mix => Some(json!({"type": "mix", "id": d["id"].as_str().or(d["mixId"].as_str()), "name": name, "image": crate::art::item_url(item, 160.0), "subtitle": data::artist_of(item)})),
        Media::Artist => None,
    }
}

/// MediaContextMenu's Play next / Add to queue: the item's tracks as fetched, tagged with the
/// item as their source, blocked ones left out (all blocked: why, instead).
fn queue_media(item: Value, kind: Media, next: bool, done: String, failed: &'static str) {
    sone_core::host::async_runtime::spawn(async move {
        let Some(all) = media_tracks(&item, kind).await else {
            toast(failed.into(), Kind::Error);
            return;
        };
        let tracks: Vec<Value> = all.iter().filter(|t| !crate::content::blocked(t)).cloned().collect();
        if tracks.is_empty() {
            match all.first().and_then(crate::content::reason) {
                Some(r) => toast(crate::content::message(r).into(), Kind::Info),
                None => toast(failed.into(), Kind::Error),
            }
            return;
        }
        controller::send(Cmd::QueueTracks { tracks, source: media_source(&item, kind), next });
        toast(done, Kind::Success);
    });
}

// ------------------------------------------------------------------ submenus

/// The playlists added to lately, newest first, kept in `rune-recent-playlists.json` beside the
/// settings (React keeps them in localStorage, sone.recent-playlists.v1).
static RECENT: LazyLock<Mutex<Vec<String>>> = LazyLock::new(|| {
    let saved = recent_path().and_then(|p| std::fs::read_to_string(p).ok()).and_then(|s| serde_json::from_str(&s).ok());
    Mutex::new(saved.unwrap_or_default())
});

fn recent_path() -> Option<std::path::PathBuf> {
    sone_core::config_dir_for_env().map(|d| d.join("rune-recent-playlists.json"))
}

fn save_recent(r: &[String]) {
    if let (Some(p), Ok(s)) = (recent_path(), serde_json::to_string(r)) {
        let _ = std::fs::write(p, s);
    }
}

/// A playlist just added to (or made) goes first among the picker's recent ones (at most 8).
fn push_recent_playlist(uuid: &str) {
    let mut r = RECENT.lock().unwrap();
    r.retain(|u| u != uuid);
    r.insert(0, uuid.to_string());
    r.truncate(8);
    save_recent(&r);
}

/// Open or close the menu's submenu `which`, driven by `rune_kit::Menu`'s WAI-ARIA hover-intent
/// and keyboard navigation (`AimMoveIntent`, Right/Enter/Space to open, Left/Escape to close).
fn set_sub(s: &mut App, which: Which, open: bool) {
    if !open {
        if let Some(c) = &mut s.nav.ctx {
            let matches_current = matches!(
                (&c.sub, which),
                (Some(Sub::AddToPlaylist { .. }), Which::Add)
                    | (Some(Sub::MoveToFolder { .. }), Which::Move)
                    | (Some(Sub::Artists), Which::Artist)
            );
            if matches_current {
                c.sub = None;
            }
        }
        return;
    }
    open_sub(s, which);
}

/// Open the menu's submenu `which` for its target (click, keyboard, or `Menu` hover-intent).
fn open_sub(s: &mut App, which: Which) {
    let Some(c) = &mut s.nav.ctx else { return };
    match (which, c.target.clone()) {
        (Which::Add, Target::Track { track, .. }) => open_add(s, vec![track_id(&track)]),
        (Which::Add, Target::Media { item, kind }) => {
            // React fetches every track id first (once per menu), then opens the submenu.
            let menu_no = MENU_GEN.load(Ordering::Relaxed);
            {
                let mut sub = SUB_IDS.lock().unwrap();
                if sub.menu_no == menu_no {
                    // already fetched for this menu (or on its way)
                    if let Some(ids) = sub.ids.clone() {
                        drop(sub);
                        open_add(s, ids);
                    }
                    return;
                }
                *sub = SubIds { menu_no, ids: None, pending: false };
            }
            bump();
            sone_core::host::async_runtime::spawn(async move {
                let ids = media_track_ids(&item, kind).await;
                let mut sub = SUB_IDS.lock().unwrap();
                if sub.menu_no != menu_no {
                    return;
                }
                match ids {
                    Some(ids) => *sub = SubIds { menu_no, ids: Some(ids), pending: true },
                    None => {
                        // nothing to open: let a later press try again
                        *sub = SubIds::default();
                        drop(sub);
                        toast("Failed to load tracks".into(), Kind::Error);
                    }
                }
                bump();
            });
        }
        (Which::Move, Target::Media { item, kind: Media::Playlist }) => {
            if !matches!(c.sub, Some(Sub::MoveToFolder { .. })) {
                c.sub = Some(Sub::MoveToFolder { uuid: data::data(&item)["uuid"].as_str().unwrap_or("").to_string(), label: data::name(&item), all: false, query: TextEdit::new("") });
            }
        }
        (Which::Artist, Target::Track { .. }) => c.sub = Some(Sub::Artists),
        _ => {}
    }
}

/// Backwards-compatible stub: `rune_kit::Menu` handles submenu hover-intent natively via
/// `AimMoveIntent` safe triangles without polling timers.
pub fn tick_hover(_s: &mut App) -> Option<Duration> {
    None
}

fn playlists() -> Vec<Value> {
    data::peek(&Key::AllPlaylists).map(|v| v["items"].as_array().cloned().unwrap_or_default()).unwrap_or_default()
}

fn add_submenu_entries(ids: &[u64], all: bool, query: &TextEdit) -> Vec<MenuEntry> {
    let ids = ids.to_vec();
    let pls = playlists();
    let mut entries = Vec::new();
    let entry_for = |i: usize, p: &Value, detailed: bool| -> MenuEntry {
        let d = data::data(p);
        let uuid = d["uuid"].as_str().unwrap_or("").to_string();
        let title = d["title"].as_str().unwrap_or("").to_string();
        // AddToPlaylistMenu: playlistCountLabel when the playlist says, else "Playlist"
        let count = if d["numberOfTracks"].is_null() && d["numberOfVideos"].is_null() { "Playlist".to_string() } else { crate::library::count_label(d) };
        let (u, l, ids) = (uuid.clone(), title.clone(), ids.clone());
        let mut item = MenuItem::new(title)
            .key(format!("atp-{i}"))
            .on_select(move |s: &mut App| {
                close(s);
                add_to_playlist(u.clone(), l.clone(), ids.clone(), None);
            });
        if detailed {
            item = item
                .description(count)
                .lead(crate::ui::with_image(crate::ui::tile(crate::ui::hue(Some(i as u64 + 20)), 32.0, i as u64 + 20, 6.0), crate::art::item_url(p, 32.0), 32.0, 6.0));
        } else {
            item = item.icon(crate::glyph::lucide(G::Plus));
        }
        MenuEntry::item(item)
    };
    if !all {
        let ids_c = ids.clone();
        entries.push(MenuEntry::item(
            MenuItem::new("Create new playlist")
                .key("atp-create")
                .icon(crate::glyph::lucide(G::Plus))
                .on_select(move |s: &mut App| {
                    close(s);
                    s.nav.create = Some(Create::new(ids_c.clone()));
                }),
        ));
        entries.push(MenuEntry::item(
            MenuItem::new("Show all playlists")
                .key("atp-all")
                .close_on_select(false)
                .on_select(|s: &mut App| {
                    if let Some(Ctx { sub: Some(Sub::AddToPlaylist { all, .. }), .. }) = &mut s.nav.ctx {
                        *all = true;
                    }
                }),
        ));
        entries.push(MenuEntry::Label("RECENT".into()));
        let recent = RECENT.lock().unwrap().clone();
        let mut shown: Vec<&Value> = recent.iter().filter_map(|u| pls.iter().find(|p| data::data(p)["uuid"].as_str() == Some(u.as_str()))).collect();
        if shown.is_empty() {
            shown = pls.iter().take(8).collect();
        }
        if pls.is_empty() && data::peek(&Key::AllPlaylists).is_none() {
            entries.push(MenuEntry::Custom(
                row().px(12.0).h(36.0).items_center().busy(true).child(glyph(G::Loader, 16.0, white(0.5))),
            ));
        }
        for (i, p) in shown.into_iter().take(8).enumerate() {
            entries.push(entry_for(i, p, false));
        }
    } else {
        let q = query.text.clone();
        entries.push(MenuEntry::item(
            MenuItem::new("← Back")
                .key("atp-back")
                .close_on_select(false)
                .on_select(|s: &mut App| {
                    if let Some(Ctx { sub: Some(Sub::AddToPlaylist { all, .. }), .. }) = &mut s.nav.ctx {
                        *all = false;
                    }
                }),
        ));
        entries.push(MenuEntry::Custom(
            row().mx(8.0).my(4.0).h(34.0).px(10.0).gap(8.0).radius(8.0).items_center().fill(white(0.06))
                .child(glyph(G::Search, 14.0, white(0.5)))
                .child(text_input(query, t(13.0, 500.0).lh(18.0)).key("atp-find").label("Find a playlist").single_line().grow(1.0).color(white(0.92)).placeholder("Find a playlist", white(0.4))
                    .on_edit(|s: &mut App| match &mut s.nav.ctx {
                        Some(Ctx { sub: Some(Sub::AddToPlaylist { query, .. }), .. }) => query,
                        _ => unreachable!("the find field only shows with its submenu"),
                    })),
        ));
        let hits: Vec<&Value> = pls.iter().filter(|p| data::matches(&data::name(p), &q)).collect();
        if hits.is_empty() {
            entries.push(MenuEntry::Custom(
                ui::empty(if pls.is_empty() { "No playlists yet" } else { "No playlists found" }).px(12.0).py(8.0),
            ));
        } else {
            for (i, p) in hits.into_iter().enumerate() {
                entries.push(entry_for(100 + i, p, true));
            }
        }
    }
    entries
}

/// Ids requested but not added, keeping repeats: one removal per added id
/// (AddToPlaylistMenu.skippedIds). The backend returns the ids it ADDED.
fn skipped_ids(requested: &[u64], added: &[u64]) -> Vec<u64> {
    let mut pending = added.to_vec();
    requested.iter().copied().filter(|id| match pending.iter().position(|p| p == id) {
        Some(i) => {
            pending.remove(i);
            false
        }
        None => true,
    }).collect()
}

fn tracks_label(n: usize) -> String {
    if n == 1 { "1 track".into() } else { format!("{n} tracks") }
}

/// The toast after a first (skip-duplicates) add: the message, and the action offered when some
/// ids were skipped as already there.
fn add_result_toast(requested: usize, added: usize, skipped: usize, l: &str) -> (String, Option<&'static str>) {
    if skipped == 0 {
        (if requested > 1 { format!("Added {requested} tracks to \"{l}\"") } else { format!("Added to \"{l}\"") }, None)
    } else if added == 0 {
        (format!("Already in \"{l}\""), Some("Add anyway"))
    } else {
        (format!("Added {} to \"{l}\" · {skipped} already there", tracks_label(added)), Some("Add them too"))
    }
}

/// The toast after "Add anyway": `requested` is the size of the first request.
fn add_again_toast(requested: usize, skipped: usize, l: &str) -> String {
    if requested > 1 { format!("Added {} again to \"{l}\"", tracks_label(skipped)) } else { format!("Added to \"{l}\" again") }
}

/// Add tracks to a playlist (AddToPlaylistMenu.handleAddToPlaylist): skip duplicates first; offer
/// to add the skipped ones anyway. `again` is the size of the first request when this is that
/// "Add anyway".
fn add_to_playlist(uuid: String, label: String, ids: Vec<u64>, again: Option<usize>) {
    sone_core::host::async_runtime::spawn(async move {
        let dupes = if again.is_some() { sone_core::tidal_api::OnDupes::Add } else { sone_core::tidal_api::OnDupes::Skip };
        let l = clip(&label, 23);
        let res = library::add_tracks_to_playlist(state(), uuid.clone(), ids.clone(), dupes).await;
        if res.is_ok() {
            data::refresh(&Key::Playlist(uuid.clone()));
            data::forget(&Key::AllPlaylists);
        }
        let failed = || toast(if ids.len() > 1 { "Failed to add tracks".into() } else { "Failed to add track".into() }, Kind::Error);
        if let Some(requested) = again {
            match res {
                Ok(_) => toast(add_again_toast(requested, ids.len(), &l), Kind::Success),
                Err(_) => failed(),
            }
            return;
        }
        match res {
            Ok(added) => {
                push_recent_playlist(&uuid);
                let skipped = skipped_ids(&ids, &added);
                match add_result_toast(ids.len(), added.len(), skipped.len(), &l) {
                    (msg, None) => toast(msg, Kind::Success),
                    (msg, Some(act)) => push_toast(msg, Kind::Info, Duration::from_millis(6000),
                        Some((act.into(), ToastAction::AddAgain { playlist: uuid, label, ids: skipped, requested: ids.len() }))),
                }
            }
            Err(_) => failed(),
        }
    });
}

// ------------------------------------------------------------------ dialogs

/// A dialog titled `title` (also its accessible name), in the app's one dialog frame.
fn dialog_frame(key: &str, title: &str, close_label: &str, body: El, close: fn(&mut App)) -> El {
    ui::dialog_frame(&format!("{key}-scrim"), key, title, (&format!("{key}-x"), close_label), 440.0, None, Some(ui::dialog_title(title)), body, close)
}

/// The playlist whose deletion the server is answering.
static DELETING: Mutex<Option<String>> = Mutex::new(None);

/// A page that no longer exists (a deleted playlist): if it's the one showing, Home takes its
/// history entry (React's replaceView), and Back and Forward skip it.
fn forget_page(s: &mut App, gone: &Page) {
    if *s.nav.page == *gone {
        *s.nav.page = Page::Home;
    }
    if s.nav.back.contains(gone) {
        s.nav.back.retain(|p| p != gone);
    }
    if s.nav.fwd.contains(gone) {
        s.nav.fwd.retain(|p| p != gone);
    }
}

/// Whether `c` is the delete confirmation for the playlist `uuid`.
fn asks_to_delete(c: &Ctx, uuid: &str) -> bool {
    c.confirm_delete && matches!(&c.target, Target::Media { item, .. } if data::data(item)["uuid"].as_str() == Some(uuid))
}

fn confirm_delete(c: &Ctx) -> El {
    let Target::Media { item, .. } = &c.target else { return el() };
    let title = data::name(item);
    let uuid = data::data(item)["uuid"].as_str().unwrap_or("").to_string();
    let busy = DELETING.lock().unwrap().is_some();
    let body = col().gap(18.0)
        .child(text(format!("Are you sure you want to delete \"{title}\"? This can't be undone.")).key("del-msg").font(t(14.0, 400.0)).color(white(0.75)).wrap())
        .child(row().gap(10.0).child(spacer())
            .child(ui::pill("del-cancel", "Cancel", None, ui::Pill::Secondary).on_press(|s: &mut App| close(s)))
            .child(ui::pill("del-ok", if busy { "Deleting…" } else { "Delete" }, None, ui::Pill::Danger).described_by("del-msg").busy(busy).on_press(move |_: &mut App| {
                // MediaContextMenu: the dialog stays, busy, until the server answers.
                if DELETING.lock().unwrap().replace(uuid.clone()).is_some() {
                    return;
                }
                bump();
                let (u, l) = (uuid.clone(), title.clone());
                sone_core::host::async_runtime::spawn(async move {
                    let res = library::delete_playlist(state(), data::user_id(), u.clone()).await;
                    let ok = res.is_ok();
                    match res {
                        Ok(()) => {
                            data::forget(&Key::Folders);
                            data::forget(&Key::AllPlaylists);
                            data::forget(&Key::FlattenedPlaylists);
                            data::forget(&Key::Playlist(u.clone()));
                            toast(format!("Deleted \"{}\"", clip(&l, 28)), Kind::Success);
                        }
                        Err(_) => toast("Failed to delete playlist".into(), Kind::Error),
                    }
                    crate::coll::later(move |s| {
                        *DELETING.lock().unwrap() = None;
                        // only the dialog that asked: the user may have opened another menu since
                        if s.nav.ctx.as_ref().is_some_and(|c| asks_to_delete(c, &u)) {
                            close(s);
                        }
                        if ok {
                            forget_page(s, &Page::Playlist(u));
                        }
                    });
                });
            })));
    dialog_frame("del-dialog", "Delete playlist?", "Close", body, |s| {
        if let Some(c) = &mut s.nav.ctx {
            c.confirm_delete = false;
        }
    })
}

fn create_modal(cr: &Create) -> El {
    let saving = cr.saving;
    let body = col().gap(14.0)
        .child(row().h(44.0).px(12.0).radius(10.0).items_center().fill(white(0.06))
            .child(text_input(&cr.title, t(14.0, 500.0).lh(20.0)).key("cp-title").label("Title").single_line().grow(1.0).color(white(0.95)).placeholder("Title", white(0.4))
                .on_edit(|s: &mut App| &mut s.nav.create.as_mut().expect("the field shows with its dialog").title)))
        .child(col().gap(4.0)
            .child(row().h(88.0).px(12.0).py(10.0).radius(10.0).fill(white(0.06))
                .child(text_input(&cr.desc, t(13.0, 400.0).lh(18.0)).key("cp-desc").label("Write a description").described_by("cp-desc-count").max_len(DESC_MAX).grow(1.0).color(white(0.9)).placeholder("Write a description", white(0.4))
                    .on_edit(|s: &mut App| &mut s.nav.create.as_mut().expect("the field shows with its dialog").desc)))
            .child(text(format!("{}/{DESC_MAX} characters", cr.desc.text.chars().count().min(DESC_MAX))).key("cp-desc-count").font(t(11.0, 400.0)).color(white(0.45))))
        .child(crate::coll::error_line(&cr.error))
        .child(theme::focusable(row().key("cp-public").role("switch").label("Make it public")).described_by("cp-public-note").checked(cr.public).gap(10.0).items_center().cursor(rune::Cursor::Pointer)
            .on_press(|s: &mut App| if let Some(c) = &mut s.nav.create { c.public = !c.public })
            .child(col().grow(1.0).a11y_hidden()
                .child(text("Make it public").font(t(14.0, 600.0)).color(white(0.92)))
                .child(text("Your playlist will be visible on your Profile and accessible by anyone.").key("cp-public-note").font(t(12.0, 400.0)).color(white(0.5)).wrap()))
            .child(ui::switch_mark(cr.public)))
        .child(row().child(spacer()).child(
            ui::pill("cp-save", "Save", saving.then_some(G::Loader), ui::Pill::Primary).busy(saving).on_press(|s: &mut App| save_playlist(s))));
    dialog_frame("cp-dialog", "Create playlist", "Close", body, |s| s.nav.create = None)
}

fn save_playlist(s: &mut App) {
    let Some(c) = &mut s.nav.create else { return };
    let title = c.title.text.trim().to_string();
    if title.is_empty() || c.saving {
        return;
    }
    c.saving = true;
    let save_no = CREATE_GEN.fetch_add(1, Ordering::Relaxed) + 1;
    let (desc, public, ids) = (c.desc.text.trim().to_string(), c.public, c.ids.clone());
    sone_core::host::async_runtime::spawn(async move {
        let access = if public { "PUBLIC" } else { "UNLISTED" };
        match library::create_playlist(state(), title.clone(), desc, access.into()).await {
            Ok(p) => {
                let uuid = serde_json::to_value(&p).ok().and_then(|v| data::data(&v)["uuid"].as_str().map(str::to_string)).unwrap_or_default();
                if !ids.is_empty() && !uuid.is_empty() {
                    let _ = library::add_tracks_to_playlist(state(), uuid.clone(), ids, sone_core::tidal_api::OnDupes::Add).await;
                }
                // Made from a folder's menu: into that folder (library.rs).
                if !uuid.is_empty() {
                    crate::library::created_playlist(uuid.clone());
                }
                data::forget(&Key::Folders);
                data::forget(&Key::AllPlaylists);
                if !uuid.is_empty() {
                    push_recent_playlist(&uuid);
                }
                *CREATED.lock().unwrap() = Some((save_no, Ok(())));
                toast(format!("Created playlist \"{}\"", clip(&title, 28)), Kind::Success);
            }
            // CreatePlaylistModal says so in the dialog, which can save again.
            Err(_) => *CREATED.lock().unwrap() = Some((save_no, Err("Failed to create playlist".into()))),
        }
        bump();
    });
}

/// Counts the create-playlist saves; the result of save `n` is `CREATED`'s `(n, …)`.
static CREATE_GEN: AtomicU64 = AtomicU64::new(0);
static CREATED: LazyLock<Mutex<Option<(u64, Result<(), String>)>>> = LazyLock::new(Default::default);

/// What the create dialog's save came to (from the poll, which owns the state): it closes once
/// its playlist exists, or says it failed and can save again. Only the latest save's answer
/// counts, and only while its dialog is still saving.
pub fn settle_create(s: &mut App) {
    let Some((save_no, res)) = CREATED.lock().unwrap().take() else { return };
    let Some(c) = &mut s.nav.create else { return };
    if !c.saving || save_no != CREATE_GEN.load(Ordering::Relaxed) {
        return;
    }
    match res {
        Ok(()) => s.nav.create = None,
        Err(e) => {
            c.saving = false;
            c.error = Some(e);
        }
    }
}

/// CreatePlaylistModal's description limit, enforced natively by `El::max_len`.
const DESC_MAX: usize = 500;

pub fn json_of_track(id: u64, title: &str, artist: &str) -> Value {
    json!({"id": id, "title": title, "artist": {"name": artist}})
}

#[cfg(test)]
mod add_to_playlist_tests {
    use super::*;

    #[test]
    fn go_to_artist_leaves_out_the_page_s_artist() {
        let duo = json!({"artists": [{"id": 1, "name": "A"}, {"id": 2, "name": "B"}]});
        let solo = json!({"artist": {"id": 1, "name": "A"}});
        assert_eq!(menu_artists(&duo, &Page::Home).len(), 2);
        assert_eq!(menu_artists(&duo, &Page::Artist(1)), vec![("B".to_string(), 2)]);
        assert!(menu_artists(&solo, &Page::Artist(1)).is_empty());
        assert_eq!(menu_artists(&solo, &Page::Artist(9)), vec![("A".to_string(), 1)]);
    }

    #[test]
    fn skipped_is_what_was_not_added() {
        assert_eq!(skipped_ids(&[1, 2, 3], &[1, 2, 3]), Vec::<u64>::new());
        assert_eq!(skipped_ids(&[1, 2, 3], &[2]), vec![1, 3]);
        assert_eq!(skipped_ids(&[7], &[]), vec![7]);
        // repeats: one removal per added id
        assert_eq!(skipped_ids(&[5, 5, 6], &[5, 6]), vec![5]);
    }

    #[test]
    fn toasts_follow_the_react_menu() {
        // everything added: a plain success with no action
        assert_eq!(add_result_toast(1, 1, 0, "Mix"), ("Added to \"Mix\"".into(), None));
        assert_eq!(add_result_toast(3, 3, 0, "Mix"), ("Added 3 tracks to \"Mix\"".into(), None));
        // the real duplicate case
        assert_eq!(add_result_toast(1, 0, 1, "Mix"), ("Already in \"Mix\"".into(), Some("Add anyway")));
        assert_eq!(add_result_toast(3, 2, 1, "Mix"), ("Added 2 tracks to \"Mix\" · 1 already there".into(), Some("Add them too")));
        assert_eq!(add_again_toast(1, 1, "Mix"), "Added to \"Mix\" again");
        assert_eq!(add_again_toast(3, 1, "Mix"), "Added 1 track again to \"Mix\"");
    }

    #[test]
    fn go_to_artist_lists_artists_with_a_page() {
        let a = |v: Value| track_artists(&v);
        assert_eq!(a(json!({"artists": [{"id": 8, "name": "Mock Ensemble"}, {"id": 7, "name": "Fixture Artist"}]})),
            vec![("Mock Ensemble".to_string(), 8), ("Fixture Artist".to_string(), 7)]);
        // no id, a repeat, or only the singular artist
        assert_eq!(a(json!({"artists": [{"name": "Nobody"}, {"id": 7, "name": "A"}, {"id": 7, "name": "A"}]})), vec![("A".to_string(), 7)]);
        assert_eq!(a(json!({"artist": {"id": 9, "name": "Solo"}})), vec![("Solo".to_string(), 9)]);
        assert_eq!(a(json!({"artist": {"name": "No id"}})), vec![]);
    }

    #[test]
    fn picker_rows_count_tracks_and_videos() {
        let label = |v: Value| crate::library::count_label(&v);
        assert_eq!(label(json!({"numberOfTracks": 1})), "1 Track");
        assert_eq!(label(json!({"numberOfTracks": 12, "numberOfVideos": 3})), "3 Videos · 12 Tracks");
        assert_eq!(label(json!({"numberOfTracks": 0, "numberOfVideos": 1})), "1 Video");
        assert_eq!(label(json!({"numberOfTracks": 0})), "0 Tracks");
    }

    #[test]
    fn toast_store_pauses_on_hover_focus_and_hidden_page() {
        let mut store = ToastStore::default();
        let data = ToastData { msg: "Saved".into(), kind: Kind::Success, action: None };
        store.stack.step(ToastEvent::Shown { key: "k1".into(), options: data, secs: Some(3.0), now: 0.0 });
        assert_eq!(store.stack.entries().len(), 1);
        assert_eq!(store.stack.next_due(), Some(3.0));

        // Hovering pauses the countdown; unhovering resumes with remaining time.
        store.hovered = true;
        assert_eq!(store.sync_pause(1.0), None);
        assert_eq!(store.stack.next_due(), None);
        store.stack.step(ToastEvent::Tick { now: 10.0 });
        assert_eq!(store.stack.entries().len(), 1, "does not expire while hovered");

        // Focus-within keeps it paused even after pointer leaves.
        store.focused = true;
        store.hovered = false;
        assert_eq!(store.sync_pause(10.0), None);
        assert_eq!(store.stack.next_due(), None);

        store.focused = false;
        let next = store.sync_pause(10.0).expect("resumes timer");
        assert!((next.as_secs_f64() - 2.0).abs() < 1e-6);

        // Hiding the window pauses; showing resumes with remaining time.
        store.stack.step(ToastEvent::Page { page: ToastPage::Hidden, now: 11.0 });
        assert_eq!(store.stack.next_due(), None);
        store.stack.step(ToastEvent::Page { page: ToastPage::Shown, now: 20.0 });
        assert!((store.stack.next_due().unwrap() - 21.0).abs() < 1e-6);

        // Expires once clock reaches due time, clearing any stale hover/focus flags.
        store.hovered = true;
        store.focused = true;
        let (closed, next) = store.tick(21.0);
        assert!(closed);
        assert_eq!(next, None);
        assert!(store.stack.entries().is_empty());
        assert!(!store.hovered && !store.focused, "tick-to-empty resets hover/focus flags");

        // Dismissing 1 of 2 toasts while hovered keeps the remaining toast paused.
        let d1 = ToastData { msg: "First".into(), kind: Kind::Info, action: None };
        let d2 = ToastData { msg: "Second".into(), kind: Kind::Success, action: None };
        store.stack.step(ToastEvent::Shown { key: "a".into(), options: d1, secs: Some(3.0), now: 30.0 });
        store.stack.step(ToastEvent::Shown { key: "b".into(), options: d2, secs: Some(3.0), now: 30.0 });
        let second_id = store.stack.entries()[1].id;
        store.hovered = true;
        assert_eq!(store.sync_pause(31.0), None);
        store.dismiss(second_id, 31.5);
        assert_eq!(store.stack.entries().len(), 1);
        assert_eq!(store.stack.next_due(), None, "remaining toast stays paused while hovered");
        let (closed, _) = store.tick(50.0);
        assert!(!closed);
        assert_eq!(store.stack.entries().len(), 1);

        // Unhovering resumes the remaining toast with its remaining ~2.0s.
        store.hovered = false;
        let next = store.sync_pause(50.0).expect("resumes remaining toast");
        assert!((next.as_secs_f64() - 2.0).abs() < 1e-6);
    }
}
