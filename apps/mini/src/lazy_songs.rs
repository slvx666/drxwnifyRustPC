//! A Slint list model over a core list handle. Rows are fetched in pages of 64 when the view needs them,
//! so a 10 000-track playlist costs only the rows on screen (Mini memory budget).

use crate::SongItem;
use drx_app::{App, ListHandle, ListSpec, SongRow};
use slint::{Model, ModelNotify, ModelTracker};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

const PAGE: usize = 64;

pub struct LazySongs {
    app: App,
    handle: Cell<ListHandle>,
    len: Cell<usize>,
    pages: RefCell<HashMap<usize, Vec<SongRow>>>,
    fetching: RefCell<HashMap<usize, tokio::task::JoinHandle<()>>>,
    /// Rows drawn without their cover yet: only these are redrawn when covers arrive, so rows that have theirs
    /// never blink (resetting the whole model made every cover reload and the list flicker).
    missing: RefCell<HashSet<usize>>,
    badges: RefCell<HashMap<usize, bool>>,
    request: Cell<u64>,
    pending: RefCell<Option<tokio::task::JoinHandle<()>>>,
    notify: ModelNotify,
}

impl LazySongs {
    pub fn new(app: App, spec: ListSpec) -> Self {
        let handle = app.open_list(spec);
        let len = app.runtime().block_on(app.list_len(handle)).unwrap_or(0);
        Self {
            app,
            handle: Cell::new(handle),
            len: Cell::new(len),
            pages: RefCell::default(),
            fetching: RefCell::default(),
            missing: RefCell::default(),
            badges: RefCell::default(),
            request: Cell::new(0),
            pending: RefCell::default(),
            notify: ModelNotify::default(),
        }
    }

    pub fn handle(&self) -> ListHandle {
        self.handle.get()
    }

    pub(crate) fn revision(&self) -> u64 {
        self.request.get()
    }

    pub fn len(&self) -> usize {
        self.len.get()
    }

    /// Switches to another list (library item clicked). The list is empty at once and fills when the count and
    /// the first rows come from the background (`nav::list_loaded` follows) — the UI thread never waits for the
    /// database: under load (a game, a busy disk) counting the liked songs took up to a second.
    pub fn reopen(&self, spec: ListSpec) {
        self.app.close_list(self.handle.get());
        self.handle.set(self.app.open_list(spec));
        self.len.set(0);
        self.pages.borrow_mut().clear();
        self.badges.borrow_mut().clear();
        self.missing.borrow_mut().clear();
        self.notify.reset();
        self.load_async();
    }

    /// Rows may have updated status (e.g. download finished).
    pub fn refresh(&self) {
        // Only rows Slint actually requested can have a stale badge.
        let changed: Vec<_> = self
            .badges
            .borrow()
            .iter()
            .filter_map(|(&i, &was)| {
                let pages = self.pages.borrow();
                let row = pages.get(&(i / PAGE))?.get(i % PAGE)?;
                (was != self.app.is_downloaded(&row.id)).then_some(i)
            })
            .collect();
        for row in changed {
            self.notify.row_changed(row);
        }
    }

    /// The rows changed: counted again in the background; the rows on screen stay until the new ones come.
    pub fn invalidate(&self) {
        if crate::nav::list_active() {
            self.load_async();
        }
    }

    fn load_async(&self) {
        for (_, task) in self.fetching.borrow_mut().drain() {
            task.abort();
        }
        let (app, h) = (self.app.clone(), self.handle.get());
        if let Some(task) = self.pending.take() {
            task.abort();
        }
        let request = self.request.get().wrapping_add(1);
        self.request.set(request);
        let generation = crate::nav::generation();
        let task = self.app.runtime().spawn(async move {
            let len = app.list_len(h).await.unwrap_or(0);
            let first = if len == 0 {
                Vec::new()
            } else {
                app.list_rows(h, 0..PAGE.min(len)).await.unwrap_or_default()
            };
            let _ = slint::invoke_from_event_loop(move || {
                if generation == crate::nav::generation()
                    && let Some(m) = crate::nav::songs()
                    && m.request.get() == request
                {
                    m.loaded(h, len, first);
                }
            });
        });
        self.pending.replace(Some(task));
    }

    /// The background count and first rows of list `h` came.
    fn loaded(&self, h: ListHandle, len: usize, first: Vec<SongRow>) {
        if h != self.handle.get() {
            return;
        }
        crate::nav::before_rows_change();
        self.len.set(len);
        {
            let mut pages = self.pages.borrow_mut();
            pages.clear();
            if !first.is_empty() {
                pages.insert(0, first);
            }
        }
        self.badges.borrow_mut().clear();
        self.missing.borrow_mut().clear();
        self.notify.reset();
        crate::nav::list_loaded(h);
    }

    /// The liked flag of a cached row with this id.
    pub fn liked_of(&self, id: &str) -> Option<bool> {
        self.pages
            .borrow()
            .values()
            .flat_map(|p| p.iter())
            .find(|r| r.id == id)
            .map(|r| r.liked)
    }

    /// A heart flipped: cached rows of this track show it at once.
    pub fn set_liked(&self, id: &str, liked: bool) {
        let mut changed = Vec::new();
        for (page, rows) in self.pages.borrow_mut().iter_mut() {
            for (i, r) in rows.iter_mut().enumerate() {
                if r.id == id && r.liked != liked {
                    r.liked = liked;
                    changed.push(page * PAGE + i);
                }
            }
        }
        for row in changed {
            self.notify.row_changed(row);
        }
    }

    /// Covers arrived: redraw the rows still waiting for theirs.
    pub fn refresh_covers(&self) {
        let waiting: Vec<usize> = self.missing.borrow().iter().copied().collect();
        for row in waiting {
            let ready = self
                .row(row)
                .and_then(|r| r.thumbnail)
                .is_some_and(|u| crate::covers::ready(&self.app, &u, crate::ROW_COVER));
            if ready {
                self.missing.borrow_mut().remove(&row);
                self.notify.row_changed(row);
            }
        }
    }

    fn cache_page(&self, page: usize, rows: Vec<SongRow>) {
            let mut pages = self.pages.borrow_mut();
            // Keep memory bounded: a handful of pages around what is on screen.
            if pages.len() >= 10 {
                pages.retain(|p, _| p.abs_diff(page) <= 4);
                self.missing.borrow_mut().retain(|i| pages.contains_key(&(i / PAGE)));
                self.badges.borrow_mut().retain(|i, _| pages.contains_key(&(i / PAGE)));
            }
            pages.insert(page, rows);
    }

    // Drawing never waits on the database. Drop requests left behind by a long scroll.
    fn request_page(&self, page: usize) {
        let mut jobs = self.fetching.borrow_mut();
        if jobs.contains_key(&page) { return; }
        jobs.retain(|p, job| {
            if p.abs_diff(page) <= 2 { return true; }
            job.abort();
            false
        });
        let (h, rev, app) = (self.handle.get(), self.request.get(), self.app.clone());
        let start = page * PAGE;
        let end = (start + PAGE).min(self.len());
        let task = self.app.runtime().spawn(async move {
            let result = app.list_rows(h, start..end).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(model) = crate::nav::songs() else { return };
                if model.handle() != h || model.request.get() != rev { return; }
                model.fetching.borrow_mut().remove(&page);
                if let Ok(rows) = result {
                    let count = rows.len();
                    model.cache_page(page, rows);
                    for i in start..start + count { model.notify.row_changed(i); }
                }
            });
        });
        jobs.insert(page, task);
    }

    pub fn row(&self, i: usize) -> Option<SongRow> {
        if i >= self.len.get() {
            return None;
        }
        let page = i / PAGE;
        if !self.pages.borrow().contains_key(&page) {
            let rows = self
                .app
                .runtime()
                .block_on(
                    self.app
                        .list_rows(self.handle.get(), page * PAGE..(page + 1) * PAGE),
                )
                .unwrap_or_default();
            self.cache_page(page, rows);
        }
        self.pages
            .borrow()
            .get(&page)
            .and_then(|p| p.get(i % PAGE))
            .cloned()
    }
}

impl Model for LazySongs {
    type Data = SongItem;

    fn row_count(&self) -> usize {
        self.len.get()
    }

    fn row_data(&self, row: usize) -> Option<SongItem> {
        if row >= self.len() { return None; }
        if !self.pages.borrow().contains_key(&(row / PAGE)) {
            self.request_page(row / PAGE);
            return Some(SongItem { index: row as i32 + 1, ..Default::default() });
        }
        self.row(row).map(|r| {
            let is_dl = self.app.is_downloaded(&r.id);
            self.badges.borrow_mut().insert(row, is_dl);
            let cover = r.thumbnail.as_deref().and_then(|u| {
                crate::cover_r(
                    &self.app,
                    u,
                    crate::ROW_COVER,
                    crate::theme_r(crate::ROW_COVER_R, crate::ROW_COVER, 44.0),
                )
            });
            if cover.is_none() && r.thumbnail.is_some() {
                self.missing.borrow_mut().insert(row);
            }
            SongItem {
                id: r.id.into(),
                title: r.title.into(),
                artists: r.artists.into(),
                duration: crate::fmt_time(r.duration_s as f64).into(),
                liked: r.liked,
                downloaded: is_dl,
                plays: r.plays.map(crate::group_digits).unwrap_or_default().into(),
                artist_id: r.artist_id.unwrap_or_default().into(),
                album_id: r.album_id.unwrap_or_default().into(),
                index: row as i32 + 1,
                has_cover: cover.is_some(),
                cover: cover.unwrap_or_default(),
            }
        })
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }
}
