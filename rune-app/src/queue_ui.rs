//! The drawer's Play queue tab (React NowPlayingDrawer QueueTab and its TrackRow), and the
//! "Playing from" navigation the player bar shares (PlayingFromLabel navigateToSource).
//!
//! History (the last ten, oldest first, a press plays one again), Now playing, then the
//! upcoming list: the manual "Next in queue" items, a divider, and the context queue "Next up
//! from" its collection. Upcoming rows drag by their grip to a new place (setQueueTracks
//! `reorder`); a row carried across the divider changes section. The grip also takes the arrow
//! keys, a step per press, which the React list has no equivalent of.

use crate::App;
use crate::controller::{self, Cmd, QItem, Source, View};
use crate::glyph::{G, glyph};
use crate::interact::{self, Anchor, Fav, Say};
use crate::theme::{self, accent};
use crate::ui::{self, t, white};
use crate::views::{self, Page};
use rune::{El, Tracked, Tx, col, el, row, spacer, text};
use rune_kit::{AutoScrollConfig, SortableItem, SortableList, SortableMove, SortableState};
use serde_json::Value;
use std::borrow::Cow;
use std::cell::RefCell;
use std::rc::Rc;

/// A row and the gap under it.
const ROW_H: f32 = 52.0;
const GAP: f32 = 4.0;

static GRIP: rune::Icon = rune::Icon { name: "lucide-grip_vertical", view: 24.0, body: r#"<circle cx="9" cy="12" r="1" fill="none" stroke="currentColor" stroke-width="2"/><circle cx="9" cy="5" r="1" fill="none" stroke="currentColor" stroke-width="2"/><circle cx="9" cy="19" r="1" fill="none" stroke="currentColor" stroke-width="2"/><circle cx="15" cy="12" r="1" fill="none" stroke="currentColor" stroke-width="2"/><circle cx="15" cy="5" r="1" fill="none" stroke="currentColor" stroke-width="2"/><circle cx="15" cy="19" r="1" fill="none" stroke="currentColor" stroke-width="2"/>"# };

/// Default [`SortableState`] for the queue list, configured with frame-paced edge auto-scroll.
pub fn default_sortable_state() -> SortableState {
    SortableState::new().auto_scroll(
        AutoScrollConfig::new()
            .edge_zone(48.0)
            .max_speed(840.0)
            .min_speed(60.0),
    )
}

thread_local! {
    /// Snapshot of `App.nav.coll.queue_sort` for `panel(v)` (which doesn't take `&App`);
    /// `Tracked`, so the drawer's region rebuilds as drag or keyboard-lift state changes.
    static SORT_SNAPSHOT: RefCell<Tracked<SortableState>> = RefCell::new(Tracked::new(default_sortable_state()));
    /// Set whenever `sync_sortable` observes a `queue_sort` change so `tick()` tells `main::poll`
    /// to redraw even while playback is paused.
    static SORT_DIRTY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn sortable_snapshot() -> SortableState {
    SORT_SNAPSHOT.with_borrow(|s| (**s).clone())
}

/// Keeps `SORT_SNAPSHOT` in sync with `s.nav.coll.queue_sort`; returns `true` when it changed.
pub(crate) fn sync_sortable(s: &App) -> bool {
    let cur = Tracked::untracked(&s.nav.coll.queue_sort);
    let changed = SORT_SNAPSHOT.with_borrow_mut(|snap| {
        if *Tracked::untracked(snap) != *cur {
            **snap = cur.clone();
            true
        } else {
            false
        }
    });
    if changed {
        SORT_DIRTY.with(|d| d.set(true));
    }
    changed
}

/// Backwards-compatible stub: `SortableList` reads viewport bounds via `watch_scroll_viewport`.
pub fn note_viewport(_r: [f32; 4]) {}

/// Backwards-compatible stub: `SortableList` reads scroll offsets via `watch_scroll_viewport`.
pub fn note_scroll(_p: rune::ScrollPos) {}

/// Reports whether `sync_sortable` observed a `SortableState` change since the last poll so
/// `main::poll` never drops a drawer redraw while playback is paused (removable once `views.rs`
/// switches to `panel_with(s, v)`).
pub fn tick(_tx: &mut Tx) -> bool {
    SORT_DIRTY.with(|d| d.replace(false))
}

/// The source types a "Playing from" link can open (isNavigableSource).
pub fn navigable(s: &Source) -> bool {
    matches!(s.kind.as_str(), "album" | "playlist" | "playlist-recs" | "mix" | "artist" | "artist-tracks" | "favorites" | "radio")
}

/// navigateToSource: the source's page.
pub fn open_source(s: &mut App, src: &Source) {
    if let Some(p) = source_page(src) {
        views::go(s, p);
    }
}

/// A page the miniplayer asked the main window to show (its show-album, show-artist and
/// show-source commands), taken by the main window's next poll.
static NAV: std::sync::Mutex<Option<Page>> = std::sync::Mutex::new(None);

pub fn request_nav(p: Option<Page>) {
    if let Some(p) = p {
        *NAV.lock().unwrap() = Some(p);
        controller::bump();
    }
}

/// From the main window's poll.
pub fn apply_nav(s: &mut App) {
    sync_sortable(s);
    let p = NAV.lock().unwrap().take();
    if let Some(p) = p {
        views::go(s, p);
    }
}

pub fn source_page(src: &Source) -> Option<Page> {
    match src.kind.as_str() {
        "album" => src.id.parse().ok().map(Page::Album),
        "playlist" | "playlist-recs" => Some(Page::Playlist(src.id.clone())),
        "mix" => Some(Page::Mix(src.id.clone(), src.name.clone(), src.subtitle.clone().unwrap_or_default())),
        "radio" => Some(Page::Mix(src.id.clone(), src.name.clone(), String::new())),
        "artist" => src.id.parse().ok().map(Page::Artist),
        "artist-tracks" => src.id.parse().ok().map(|id| Page::ArtistTracks(id, src.name.clone())),
        "favorites" => Some(Page::Loved),
        _ => None,
    }
}

/// Text that brightens under the pointer, as the React links do (`hover:text-th-text-primary`).
fn hover_text(t: El) -> El {
    el().shrink().min_w(0.0).hover_group().child(t.group_color(white(0.92)))
}

/// A queue or Suggested row's artists: each a link to its page (the track rows' shared
/// views::artist_links_in, at the rows' 11 pt).
pub fn row_artists(key: &str, track: &Value) -> El {
    views::artist_links_in(key, track, t(11.0, 400.0), white(0.5)).shrink()
}

fn heading(label: &str) -> El {
    text(label.to_uppercase()).font(t(13.0, 700.0).tracking(0.8)).color(white(theme::TEXT_MUTED)).role("heading").label(label.to_string())
}

/// "Next up from <source>" with the name as a link when it has a page; "Next up" without one.
fn next_up_from(src: Option<&Source>, key: &str) -> El {
    let Some(src) = src else { return heading("Next up") };
    let mut r = row().gap(4.0).items_center().min_w(0.0).shrink()
        .child(text("NEXT UP FROM").font(t(13.0, 700.0).tracking(0.8)).color(white(theme::TEXT_MUTED)).a11y_hidden());
    let name = text(src.name.to_uppercase()).font(t(13.0, 700.0).tracking(0.8)).color(white(theme::TEXT_MUTED)).truncate();
    if navigable(src) {
        let s2 = src.clone();
        r = r.child(theme::focusable(row().key(key.to_string()).role("link").label(src.name.clone())).shrink().min_w(0.0).radius(4.0).cursor(rune::Cursor::Pointer)
            .on_press(move |s: &mut App| open_source(s, &s2))
            .child(hover_text(name)));
    } else {
        r = r.child(name);
    }
    r.role("heading").label(format!("Next up from {}", src.name))
}

/// The queue tab.
pub fn panel(v: &View) -> El {
    let sort_state = sortable_snapshot();
    panel_with_state(v, &sort_state)
}

/// The queue tab reading `SortableState` directly from `s` (available for integration cleanup).
#[allow(dead_code)]
pub fn panel_with(s: &App, v: &View) -> El {
    let sort_state = (*s.nav.coll.queue_sort).clone();
    panel_with_state(v, &sort_state)
}

fn panel_with_state(v: &View, sort_state: &SortableState) -> El {
    let mut c = col().w_full().gap(24.0);
    if !v.history.is_empty() {
        let mut list = col().w_full().gap(2.0);
        for (i, item) in v.history.iter().enumerate() {
            list = list.child(track_row(v, item, Kind::History, format!("qh-{i}")));
        }
        c = c.child(col().w_full().gap(12.0).child(heading("History")).child(list));
    }
    if let Some(cur) = &v.current {
        c = c.child(col().w_full().gap(12.0).child(heading("Now playing")).child(track_row(v, cur, Kind::Current, "qp-now".into())));
    }
    if !v.queue.is_empty() {
        let head: El = if v.manual_len > 0 { heading("Next in queue") } else { next_up_from(v.source.as_ref(), "qp-source") };
        let clear = theme::focusable(row().key("qp-clear").role("button").label("Clear")).h(26.0).px(10.0).radius(13.0).items_center().hover(white(0.08)).cursor(rune::Cursor::Pointer)
            .on_press(|_: &mut App| controller::send(Cmd::ClearQueue))
            .child(text("Clear").font(t(11.0, 600.0)).color(white(0.7)).a11y_hidden());
        c = c.child(col().w_full().gap(12.0)
            .child(row().w_full().gap(8.0).items_center().child(head).child(spacer()).child(clear))
            .child(upcoming(v, sort_state)));
    }
    if v.queue.is_empty() && v.current.is_none() {
        c = c.child(col().w_full().py(64.0).gap(12.0).items_center()
            .child(glyph(G::Music, 40.0, white(0.25)))
            .child(text("Queue is empty").font(t(13.0, 500.0)).color(white(0.4))));
    }
    c
}

/// Maps a virtual-row reorder (`vfrom -> vto` in `0..count`, where `divider` occupies virtual
/// index `mc` when `divider` is true) to the target upcoming index (`0..len`) for
/// `Cmd::MoveQueued`. Crossing the divider moves the track into the other section.
fn virtual_move_to_upcoming(vfrom: usize, vto: usize, len: usize, mc: usize, divider: bool) -> Option<usize> {
    if len == 0 {
        return None;
    }
    if !divider {
        let to = vto.min(len - 1);
        return (to != vfrom).then_some(to);
    }
    if vfrom == mc {
        return None;
    }
    let from = if vfrom > mc { vfrom - 1 } else { vfrom };
    let to = match vto.cmp(&mc) {
        std::cmp::Ordering::Less => vto,
        std::cmp::Ordering::Greater => vto - 1,
        std::cmp::Ordering::Equal => {
            if from < mc { mc } else { mc.saturating_sub(1) }
        }
    }
    .min(len - 1);
    (to != from).then_some(to)
}

/// The upcoming list, built only while in or near view (a queue can hold thousands): the
/// manual items, a non-draggable divider row when the context queue follows them, then the
/// context queue. Driven by `rune_kit::SortableList::virtual_rows` with `AutoScrollConfig` and
/// keyboard reordering.
fn upcoming(v: &View, sort_state: &SortableState) -> El {
    let items = Rc::new(v.queue.clone());
    let len = items.len();
    let mc = v.manual_len.min(len);
    let divider = mc > 0 && mc < len;
    let count = len + divider as usize;
    // virtual index -> upcoming index (None: the divider)
    let at = move |vi: usize| -> Option<usize> {
        if divider && vi == mc { None } else if divider && vi > mc { Some(vi - 1) } else { Some(vi) }
    };
    let ctx = v.context_source.clone().or(v.source.clone());
    let keys_version = {
        use std::hash::{BuildHasher, BuildHasherDefault};
        BuildHasherDefault::<std::collections::hash_map::DefaultHasher>::default().hash_one((items.iter().map(|q| q.qid.as_str()).collect::<Vec<_>>(), mc))
    };
    let (keys, view) = (items.clone(), Rc::new(v.clone()));
    let dragging_id = sort_state.dragging_id().map(str::to_owned);
    let kit = theme::current_kit();
    let list = SortableList::<App>::new("qp-rows")
        .label("Play queue")
        .gap(GAP)
        .scroll_viewport_key("drawer-scroll")
        .state(sort_state, |s: &mut App| {
            sync_sortable(s);
            &mut *s.nav.coll.queue_sort
        })
        .virtual_rows(
            count,
            ROW_H,
            move |_: &App, vi| match at(vi) {
                Some(i) => Cow::Owned(keys[i].qid.clone()),
                None => Cow::Borrowed("qp-divider"),
            },
            move |_: &App, vi| match at(vi) {
                None => {
                    let label = ctx
                        .as_ref()
                        .map_or_else(|| "Next up".to_string(), |s| format!("Next up from {}", s.name));
                    SortableItem::new(
                        "qp-divider",
                        label,
                        row().key("qp-divider").w_full().h(ROW_H).items_end().pb(10.0).child(next_up_from(ctx.as_ref(), "qp-ctx-source")),
                    )
                    .draggable(false)
                }
                Some(i) => queued_item(&view, &items[i], dragging_id.as_deref()),
            },
        )
        .virtual_draggable(move |_: &App, vi| !(divider && vi == mc))
        .virtual_rows_version(keys_version)
        .on_drag_start(|s: &mut App| { sync_sortable(s); })
        .on_move(move |s: &mut App, mv: SortableMove| {
            sync_sortable(s);
            if let Some(to) = virtual_move_to_upcoming(mv.from_index, mv.to_index, len, mc, divider) {
                controller::send(Cmd::MoveQueued { qid: mv.item_id, to });
            }
        })
        .build(&kit);
    col().w_full().on_focus_within_change(|s: &mut App, _, _| { sync_sortable(s); }).child(list)
}

fn queued_item(v: &View, item: &QItem, dragging_id: Option<&str>) -> SortableItem {
    let dragged = dragging_id == Some(item.qid.as_str());
    let qid = item.qid.clone();
    let title = item.title.clone();
    let r = track_row(v, item, Kind::Queued, format!("qp-{}", item.qid));
    SortableItem::with_handle(qid.clone(), title.clone(), move |handle| {
        let grip = handle.bind(
            el().key(format!("qp-{qid}-grip"))
                .role("button")
                .label(format!("Move {title}"))
                .size(24.0, ROW_H)
                .radius(6.0)
                .items_center()
                .justify_center()
                .cursor(if dragged { rune::Cursor::Grabbing } else { rune::Cursor::Grab })
                .child(rune::icon(&GRIP, 14.0).color(white(0.35)).a11y_hidden()),
        );
        row().w_full().gap(4.0).items_center().child(grip).child(r.grow(1.0).min_w(0.0))
    })
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    History,
    Current,
    Queued,
}

/// TrackRow: cover (the playing bars over it while it plays), title with its badges, artist
/// and album as links, then More options, the heart and (for an upcoming item) Remove. An
/// unavailable row greys and only says so; History rows are dimmed.
fn track_row(v: &View, item: &QItem, kind: Kind, key: String) -> El {
    let active = kind == Kind::Current;
    let unavailable = item.unavailable && !active;
    let mut cover = ui::with_image(ui::tile(ui::hue(Some(item.id)), 40.0, item.id, 4.0), crate::art::cover(item.cover.as_deref(), 40.0), 40.0, 4.0);
    if active && v.playing && !unavailable {
        cover = cover.child(row().absolute(0.0, 0.0).size(40.0, 40.0).radius(4.0).fill(theme::black(0.4)).items_center().justify_center().child(ui::eq(true, &format!("{key}-eq"))));
    }
    let mut title = row().gap(6.0).min_w(0.0).items_center()
        .child(text(item.title.clone()).font(t(13.0, 500.0)).color(if active { accent() } else { white(theme::TEXT) }).truncate().shrink());
    if let Some(b) = crate::content::badges(item.explicit, item.ai) {
        title = title.child(b);
    }
    let mut sub = row().gap(0.0).min_w(0.0).items_center().child(row_artists(&key, &item.track));
    if !item.album.is_empty() {
        sub = sub.child(text(" · ").font(t(11.0, 400.0)).color(white(0.5)).a11y_hidden());
        let album = text(item.album.clone()).font(t(11.0, 400.0)).color(white(0.5)).truncate().shrink();
        sub = match item.album_id {
            Some(id) => sub.child(hover_text(album).cursor(rune::Cursor::Pointer).on_press(move |s: &mut App| views::go(s, Page::Album(id)))),
            None => sub.child(album),
        };
    }
    let track = (*item.track).clone();
    let (t1, t2, more_key) = (track.clone(), track, format!("{key}-more"));
    let mk = more_key.clone();
    let loved = interact::is_fav(Fav::Track, &item.id.to_string());
    let (fid, fl) = (item.id.to_string(), item.title.clone());
    let mut actions = row().gap(2.0).items_center()
        .child(ui::icon_button::<App>(&more_key, "More options", G::More, 15.0, white(0.45))
            .on_press(move |s: &mut App| interact::open_track(s, t1.clone(), None, Anchor::Below(mk.clone()))))
        .child(ui::icon_button::<App>(&format!("{key}-love"), if loved { "Remove from Loved tracks" } else { "Add to Loved tracks" }, if loved { G::HeartFilled } else { G::Heart }, 15.0, if loved { accent() } else { white(0.45) })
            .on_press(move |_: &mut App| interact::toggle_fav(Fav::Track, fid.clone(), fl.clone(), Say::LovedShort)));
    if kind == Kind::Queued {
        let q = item.qid.clone();
        actions = actions.child(ui::icon_button::<App>(&format!("{key}-rm"), "Remove", G::Close, 14.0, white(0.45))
            .on_press(move |_: &mut App| controller::send(Cmd::RemoveQueued(q.clone()))));
    }
    let q = item.qid.clone();
    let play = move |_: &mut App| {
        if unavailable {
            interact::toast("Track unavailable".into(), interact::Kind::Info);
            return;
        }
        match kind {
            Kind::History => controller::send(Cmd::PlayHistory(q.clone())),
            Kind::Queued => controller::send(Cmd::PlayQueued(q.clone())),
            Kind::Current => {}
        }
    };
    // Not an accessible node (it has none in React either); its buttons are.
    let mut r = theme::focusable_row(row().key(key).role("presentation")).w_full().h(ROW_H).px(10.0).gap(12.0).radius(8.0).items_center()
        .on_press(play)
        .on_secondary_press(move |s: &mut App, p, _| interact::open_track(s, t2.clone(), None, Anchor::Point(p.x, p.y)))
        .child(cover)
        .child(col().grow(1.0).min_w(0.0).gap(2.0).child(title).child(sub))
        .child(actions);
    r = if active && !unavailable {
        r.fill(white(0.08))
    } else if unavailable {
        r
    } else {
        r.hover(white(0.05)).cursor(rune::Cursor::Pointer)
    };
    if kind == Kind::History || unavailable {
        r = r.opacity(0.5);
    }
    r
}

#[cfg(test)]
mod tests {
    use super::virtual_move_to_upcoming;

    #[test]
    fn reorders_without_divider() {
        assert_eq!(virtual_move_to_upcoming(0, 0, 5, 0, false), None);
        assert_eq!(virtual_move_to_upcoming(0, 1, 5, 0, false), Some(1));
        assert_eq!(virtual_move_to_upcoming(4, 0, 5, 0, false), Some(0));
        assert_eq!(virtual_move_to_upcoming(1, 9, 5, 0, false), Some(4));
    }

    #[test]
    fn reorders_across_the_manual_context_divider() {
        // two manual, three context: virtual rows 0:m0, 1:m1, 2:DIV, 3:c2, 4:c3, 5:c4
        assert_eq!(virtual_move_to_upcoming(2, 0, 5, 2, true), None, "divider is not draggable");
        assert_eq!(virtual_move_to_upcoming(0, 1, 5, 2, true), Some(1), "reorders within manual");
        assert_eq!(virtual_move_to_upcoming(1, 2, 5, 2, true), Some(2), "last manual crossing divider joins context");
        assert_eq!(virtual_move_to_upcoming(0, 3, 5, 2, true), Some(2), "manual dropped past divider joins context");
        assert_eq!(virtual_move_to_upcoming(3, 2, 5, 2, true), Some(1), "first context crossing divider joins manual");
        assert_eq!(virtual_move_to_upcoming(4, 1, 5, 2, true), Some(1), "context dropped above divider joins manual");
        assert_eq!(virtual_move_to_upcoming(3, 5, 5, 2, true), Some(4), "reorders within context");
    }
}
