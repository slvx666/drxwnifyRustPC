//! The library panel as a lazy model: covers are requested only for rows the view actually shows
//! (a VK account alone brings hundreds of playlists).

use crate::LibItem;
use drx_app::{App, LibraryEntry, LibraryGroup, LibraryKind};
use slint::{Model, ModelNotify, ModelTracker, SharedString};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

enum Photo {
    Loading,
    Ready(String),
    RetryAt(Instant),
}

pub struct LazyLibrary {
    app: App,
    entries: RefCell<Vec<LibraryEntry>>,
    /// Rows drawn without their cover yet; only these redraw when covers arrive (no flicker of the others).
    missing: RefCell<HashSet<usize>>,
    notify: ModelNotify,
    pins: RefCell<Vec<String>>,
    photos: RefCell<HashMap<String, Photo>>,
    slots: Arc<tokio::sync::Semaphore>,
}

impl LazyLibrary {
    pub fn new(app: App) -> Self {
        Self {
            photos: RefCell::default(),
            slots: Arc::new(tokio::sync::Semaphore::new(3)),
            pins: RefCell::new(
                std::fs::read(app.profile().root().join("mini-pins.json"))
                    .ok()
                    .and_then(|b| serde_json::from_slice(&b).ok())
                    .unwrap_or_default(),
            ),
            app,
            entries: RefCell::default(),
            missing: RefCell::default(),
            notify: ModelNotify::default(),
        }
    }

    fn artist_photo(&self, entry: &LibraryEntry) -> Option<String> {
        let mut photos = self.photos.borrow_mut();
        match photos.get(&entry.id) {
            Some(Photo::Ready(url)) => return Some(url.clone()),
            Some(Photo::Loading) => return None,
            Some(Photo::RetryAt(t)) if *t > Instant::now() => return None,
            _ => {}
        }
        let (id, name) = (entry.id.clone(), entry.title.clone());
        photos.insert(id.clone(), Photo::Loading);
        let (app, slots) = (self.app.clone(), self.slots.clone());
        self.app.runtime().spawn(async move {
            let Ok(_permit) = slots.acquire().await else {
                return;
            };
            let url = tokio::time::timeout(
                Duration::from_secs(15),
                app.library_artist_photo(&id, &name),
            )
            .await
            .ok()
            .flatten();
            let _ = slint::invoke_from_event_loop(move || {
                let Some(model) = crate::LIBRARY.with_borrow(|slot| slot.clone()) else {
                    return;
                };
                let result = match url {
                    Some(url) => Photo::Ready(url),
                    None => Photo::RetryAt(Instant::now() + Duration::from_secs(60)),
                };
                model.photos.borrow_mut().insert(id.clone(), result);
                // Filtering, sorting and pinning can all change the row during a lookup.
                let row = model
                    .entries
                    .borrow()
                    .iter()
                    .position(|e| e.group == LibraryGroup::Artists && e.id == id);
                if let Some(row) = row {
                    model.notify.row_changed(row);
                }
            });
        });
        None
    }

    pub fn toggle_pin(&self, key: String) -> std::io::Result<()> {
        let mut next = self.pins.borrow().clone();
        if let Some(i) = next.iter().position(|k| k == &key) {
            next.remove(i);
        } else {
            next.insert(0, key);
        }
        drx_core::paths::write_atomic(
            &self.app.profile().root().join("mini-pins.json"),
            &serde_json::to_vec(&next)?,
        )?;
        self.pins.replace(next);
        Ok(())
    }

    pub fn set(&self, mut entries: Vec<LibraryEntry>) {
        {
            let pins = self.pins.borrow();
            if !pins.is_empty() {
                entries.sort_by_cached_key(|e| {
                    let key = pin_key(e);
                    pins.iter().position(|k| k == &key).unwrap_or(usize::MAX)
                });
            }
        }
        *self.entries.borrow_mut() = entries;
        self.missing.borrow_mut().clear();
        self.notify.reset();
    }

    /// Covers arrived: redraw the rows still waiting for theirs.
    pub fn refresh_covers(&self) {
        let waiting: Vec<usize> = self.missing.borrow().iter().copied().collect();
        for row in waiting {
            let ready = self
                .entries
                .borrow()
                .get(row)
                .and_then(|e| e.thumbnail.clone())
                .is_some_and(|u| crate::covers::ready(&self.app, &u, crate::ROW_COVER));
            if ready {
                self.missing.borrow_mut().remove(&row);
                self.notify.row_changed(row);
            }
        }
    }

    pub fn len(&self) -> usize {
        self.entries.borrow().len()
    }
}

impl Model for LazyLibrary {
    type Data = LibItem;

    fn row_count(&self) -> usize {
        self.entries.borrow().len()
    }

    fn row_data(&self, row: usize) -> Option<LibItem> {
        let mut e = self.entries.borrow().get(row).cloned()?;
        let is_artist = e.group == LibraryGroup::Artists;
        if is_artist
            && e.thumbnail
                .as_deref()
                .is_none_or(|url| url.trim().is_empty())
        {
            e.thumbnail = self.artist_photo(&e);
            if e.thumbnail.is_some() {
                self.entries.borrow_mut()[row].thumbnail = e.thumbnail.clone();
            }
        }
        let radius = if is_artist {
            crate::ROW_COVER as f32 / 2.0
        } else {
            crate::theme_r(crate::ROW_COVER_R, crate::ROW_COVER, 44.0)
        };
        let cover = e
            .thumbnail
            .as_deref()
            .and_then(|u| crate::cover_r(&self.app, u, crate::ROW_COVER, radius));
        if cover.is_none() && e.thumbnail.is_some() {
            self.missing.borrow_mut().insert(row);
        }
        let downloaded =
            e.id == "downloads" || (e.kind == LibraryKind::Album && self.app.is_downloaded(&e.id));
        let key = pin_key(&e);
        Some(LibItem {
            pinned: self.pins.borrow().contains(&key),
            pin_key: key.into(),
            title: e.title.into(),
            subtitle: e.subtitle.into(),
            kind: SharedString::from(kind_name(e.kind)),
            artwork_kind: match e.group {
                LibraryGroup::Artists => "artist",
                LibraryGroup::Liked if e.kind != LibraryKind::Top => "liked",
                _ => kind_name(e.kind),
            }
            .into(),
            thumb: e.thumbnail.clone().unwrap_or_default().into(),
            id: e.id.into(),
            has_cover: cover.is_some(),
            cover: cover.unwrap_or_default(),
            downloaded,
        })
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }
}

/// The `kind` string the UI uses for a library entry.
pub fn kind_name(k: LibraryKind) -> &'static str {
    match k {
        LibraryKind::Liked => "liked",
        LibraryKind::Playlist => "playlist",
        LibraryKind::Album => "album",
        LibraryKind::Artist => "artist",
        LibraryKind::Remote => "remote",
        LibraryKind::Top => "top",
    }
}

fn pin_key(e: &LibraryEntry) -> String {
    format!("{:?}:{}", e.group, e.id)
}
