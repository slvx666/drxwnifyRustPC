//! Persistent recent album, EP and artist entries (not saved in the SQLite library).
//! Kept in `pc_recents.json` inside the profile folder (a PC-only file) and loaded/written off the UI thread.

use crate::{App, AppEvent, LibraryEntry, LibraryGroup, LibraryKind};
use drx_catalog::model::{Track, best_image};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const FILE: &str = "pc_recents.json";
const MAX_RECENTS: usize = 60;
const DEDUPE_MS: i64 = 2_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecentKind {
    Album,
    Ep,
    Artist,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentEntry {
    pub kind: RecentKind,
    /// Library panel id (`al:<id>`, `ar:<id>`, `yt:list:<id>`, `yt:ch:<id>`, or local DB id).
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub thumbnail: Option<String>,
    /// True when the entry opens as a remote catalog list (`LibraryKind::Remote`).
    #[serde(default)]
    pub remote: bool,
    /// Unix ms when the entry was last opened or played.
    pub last_ms: i64,
}

impl RecentEntry {
    fn group(&self) -> LibraryGroup {
        match self.kind {
            RecentKind::Artist => LibraryGroup::Artists,
            RecentKind::Album | RecentKind::Ep => LibraryGroup::Albums,
        }
    }

    fn library_kind(&self) -> LibraryKind {
        if self.remote {
            LibraryKind::Remote
        } else {
            match self.kind {
                RecentKind::Artist => LibraryKind::Artist,
                RecentKind::Album | RecentKind::Ep => LibraryKind::Album,
            }
        }
    }

    fn into_library_entry(self) -> LibraryEntry {
        let group = self.group();
        let kind = self.library_kind();
        let subtitle = if self.subtitle.trim().is_empty() {
            match self.kind {
                RecentKind::Artist => "Исполнитель".to_string(),
                RecentKind::Ep => "EP".to_string(),
                RecentKind::Album => "Альбом".to_string(),
            }
        } else {
            self.subtitle
        };
        LibraryEntry {
            kind,
            id: self.id,
            title: self.title,
            subtitle,
            thumbnail: self.thumbnail.filter(|s| !s.is_empty()),
            pinned: false,
            group,
            added_ms: self.last_ms,
            updated_ms: self.last_ms,
        }
    }
}

pub(crate) struct Recents {
    path: PathBuf,
    entries: Arc<Mutex<Option<Vec<RecentEntry>>>>,
    io_lock: Arc<Mutex<()>>,
}

impl Recents {
    pub(crate) fn new(profile_root: &Path) -> Self {
        Self {
            path: profile_root.join(FILE),
            entries: Arc::new(Mutex::new(None)),
            io_lock: Arc::new(Mutex::new(())),
        }
    }

    fn snapshot_blocking(
        path: &Path,
        entries: &Mutex<Option<Vec<RecentEntry>>>,
        io_lock: &Mutex<()>,
    ) -> Vec<RecentEntry> {
        if let Some(list) = entries.lock().expect("recents").clone() {
            return list;
        }
        let _io = io_lock.lock().expect("recents io");
        if let Some(list) = entries.lock().expect("recents").clone() {
            return list;
        }
        let loaded = read_file(path);
        *entries.lock().expect("recents") = Some(loaded.clone());
        loaded
    }

    async fn load(&self) -> Vec<RecentEntry> {
        if let Some(list) = self.entries.lock().expect("recents").clone() {
            return list;
        }
        let path = self.path.clone();
        let entries = self.entries.clone();
        let io_lock = self.io_lock.clone();
        tokio::task::spawn_blocking(move || Self::snapshot_blocking(&path, &entries, &io_lock))
            .await
            .unwrap_or_default()
    }

    fn record_blocking(
        path: &Path,
        entries: &Mutex<Option<Vec<RecentEntry>>>,
        io_lock: &Mutex<()>,
        incoming: Vec<RecentEntry>,
    ) -> bool {
        let now_ms = crate::songs::now_ms();
        let _io = io_lock.lock().expect("recents io");
        let mut guard = entries.lock().expect("recents");
        let list = guard.get_or_insert_with(|| read_file(path));
        let mut changed = false;
        for entry in incoming {
            if upsert_entry(list, entry, now_ms) {
                changed = true;
            }
        }
        if !changed {
            return false;
        }
        let snapshot = list.clone();
        drop(guard);
        if let Ok(bytes) = serde_json::to_vec(&snapshot) {
            let _ = drx_core::paths::write_atomic(path, &bytes);
        }
        true
    }
}

fn read_file(path: &Path) -> Vec<RecentEntry> {
    let mut list: Vec<RecentEntry> = std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    list.retain(|e| !e.id.trim().is_empty() && !e.title.trim().is_empty());
    list.sort_by(|a, b| b.last_ms.cmp(&a.last_ms));
    list.truncate(MAX_RECENTS);
    list
}

fn raw_id(id: &str) -> &str {
    id.strip_prefix("al:")
        .or_else(|| id.strip_prefix("ar:"))
        .or_else(|| id.strip_prefix("yt:list:"))
        .or_else(|| id.strip_prefix("yt:ch:"))
        .unwrap_or(id)
}

fn key_of(group: LibraryGroup, id: &str) -> (bool, String) {
    (group == LibraryGroup::Artists, raw_id(id).to_string())
}

fn is_generic_subtitle(s: &str) -> bool {
    let t = s.trim();
    t.is_empty() || matches!(t, "Альбом" | "Исполнитель")
}

/// Inserts or moves `incoming` to the front of `list`. Returns true if the list or disk snapshot changed.
fn upsert_entry(list: &mut Vec<RecentEntry>, mut incoming: RecentEntry, now_ms: i64) -> bool {
    incoming.id = incoming.id.trim().to_string();
    incoming.title = incoming.title.trim().to_string();
    incoming.subtitle = incoming.subtitle.trim().to_string();
    incoming.thumbnail = incoming
        .thumbnail
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if incoming.id.is_empty() || incoming.title.is_empty() {
        return false;
    }
    let ts = if incoming.last_ms > 0 {
        incoming.last_ms
    } else {
        now_ms
    };
    incoming.last_ms = ts;

    let key = key_of(incoming.group(), &incoming.id);
    if let Some(pos) = list.iter().position(|e| key_of(e.group(), &e.id) == key) {
        let existing = &list[pos];
        let mut merged = existing.clone();
        merged.last_ms = ts.max(existing.last_ms);

        // Preserve EP classification if a later playback update only reports a generic album.
        if incoming.kind == RecentKind::Ep || existing.kind != RecentKind::Ep {
            merged.kind = incoming.kind;
        }
        // Keep richer metadata when available.
        if !incoming.title.is_empty() {
            merged.title = incoming.title;
        }
        if !incoming.subtitle.is_empty()
            && (is_generic_subtitle(&existing.subtitle)
                || existing.kind != RecentKind::Ep
                || incoming.kind == RecentKind::Ep)
            && !is_generic_subtitle(&incoming.subtitle)
        {
            merged.subtitle = incoming.subtitle;
        } else if merged.subtitle.is_empty() {
            merged.subtitle = incoming.subtitle;
        }
        if incoming.thumbnail.is_some() {
            merged.thumbnail = incoming.thumbnail;
        }
        if !incoming.remote && existing.remote {
            merged.id = incoming.id;
            merged.remote = false;
        } else if incoming.remote == existing.remote {
            merged.id = incoming.id;
        }

        let meta_same = merged.kind == existing.kind
            && merged.id == existing.id
            && merged.title == existing.title
            && merged.subtitle == existing.subtitle
            && merged.thumbnail == existing.thumbnail
            && merged.remote == existing.remote;
        if pos == 0 && meta_same && merged.last_ms.saturating_sub(existing.last_ms) < DEDUPE_MS {
            return false;
        }
        list.remove(pos);
        list.insert(0, merged);
        return true;
    }

    list.insert(0, incoming);
    list.sort_by(|a, b| b.last_ms.cmp(&a.last_ms));
    list.truncate(MAX_RECENTS);
    true
}

// Do not reorder recents or resurrect a removed artist when a lookup finishes.
fn fill_photo(list: &mut [RecentEntry], id: &str, url: &str) -> bool {
    let Some(row) = list
        .iter_mut()
        .find(|e| e.kind == RecentKind::Artist && e.id == id)
    else {
        return false;
    };
    if url.trim().is_empty()
        || row
            .thumbnail
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
    {
        return false;
    }
    row.thumbnail = Some(url.to_owned());
    true
}

impl App {
    pub async fn library_artist_photo(&self, id: &str, name: &str) -> Option<String> {
        let raw = raw_id(id);
        let db_id = raw.to_owned();
        let cached = self
            .store()
            .call(move |c| {
                let url: Option<String> = c
                    .query_row(
                        "SELECT thumbnailUrl FROM artist
                 WHERE (id = ?1 OR id = 'SP_' || ?1 OR spotifyId = ?1)
                   AND length(trim(thumbnailUrl)) > 0 LIMIT 1",
                        [&db_id],
                        |r| r.get(0),
                    )
                    .ok();
                Ok(url)
            })
            .await
            .ok()
            .flatten();
        let photo = if let Some(url) = cached {
            url
        } else if raw.starts_with("UC") {
            self.yt().browse(raw, None).await.ok()?.thumbnail?
        } else {
            let cid = crate::home::catalog_id_of(raw);
            let direct = if let Some(cid) = cid.as_deref() {
                self.catalog_artist(cid)
                    .await
                    .and_then(|page| best_image(&page.images, 160).map(|i| i.url.clone()))
            } else {
                None
            };
            if let Some(url) = direct.filter(|s| !s.is_empty()) {
                url
            } else {
                let found = self
                    .spotify_or_public()
                    .search_artists(name, 6)
                    .await
                    .ok()?;
                let artist = found.iter().find(|a| match cid.as_deref() {
                    Some(id) if !id.starts_with("ym_") => a.id == id,
                    _ => a.name.trim().eq_ignore_ascii_case(name.trim()),
                })?;
                best_image(&artist.images, 160)?.url.clone()
            }
        };
        if photo.trim().is_empty() {
            return None;
        }
        let app = self.clone();
        let (key, url) = (id.to_owned(), photo.clone());
        let _ = tokio::task::spawn_blocking(move || {
            let recent = &app.inner.recents;
            let _io = recent.io_lock.lock().expect("recents io");
            let mut guard = recent.entries.lock().expect("recents");
            let Some(list) = guard.as_mut() else { return };
            if fill_photo(list, &key, &url) {
                let snapshot = list.clone();
                drop(guard);
                if let Ok(bytes) = serde_json::to_vec(&snapshot) {
                    let _ = drx_core::paths::write_atomic(&recent.path, &bytes);
                }
            }
        })
        .await;
        Some(photo)
    }

    /// Appends recent album/EP/artist entries that are not already present in `entries` (saved or remote).
    pub(crate) async fn merge_recent_entries(&self, entries: &mut Vec<LibraryEntry>) {
        let recents = self.inner.recents.load().await;
        if recents.is_empty() {
            return;
        }
        let mut existing: HashSet<(bool, String)> = entries
            .iter()
            .filter(|e| matches!(e.group, LibraryGroup::Albums | LibraryGroup::Artists))
            .map(|e| key_of(e.group, &e.id))
            .collect();
        for entry in recents {
            let key = key_of(entry.group(), &entry.id);
            if existing.insert(key.clone()) {
                entries.push(entry.into_library_entry());
            } else if let Some(row) = entries
                .iter_mut()
                .find(|row| row.group == entry.group() && key_of(row.group, &row.id) == key)
            {
                if row.thumbnail.as_deref().is_none_or(|s| s.trim().is_empty()) {
                    row.thumbnail = entry.thumbnail;
                }
                row.updated_ms = row.updated_ms.max(entry.last_ms);
                row.added_ms = row.added_ms.max(entry.last_ms);
            }
        }
    }

    /// Records a single opened album, EP or artist in the background without blocking the UI thread.
    pub fn record_recent(&self, entry: RecentEntry) {
        self.record_recents(vec![entry]);
    }

    /// Records a batch of recent entries off-thread and notifies the library panel when changed.
    pub fn record_recents(&self, incoming: Vec<RecentEntry>) {
        if incoming.is_empty() {
            return;
        }
        let path = self.inner.recents.path.clone();
        let entries = self.inner.recents.entries.clone();
        let io_lock = self.inner.recents.io_lock.clone();
        let events = self.inner.events.clone();
        self.runtime.spawn(async move {
            let changed = tokio::task::spawn_blocking(move || {
                Recents::record_blocking(&path, &entries, &io_lock, incoming)
            })
            .await
            .unwrap_or(false);
            if changed {
                let _ = events.send(AppEvent::LibraryChanged);
            }
        });
    }

    /// Records the album and primary artist of a playing track without blocking.
    pub fn record_played_track(&self, track: &Track) {
        let mut batch = Vec::new();
        let artist_names = track.artist_names();
        if let Some(album) = &track.album {
            let raw = album.id.trim();
            let name = album.name.trim();
            if !raw.is_empty() && !name.is_empty() {
                let id = if raw.starts_with("MPRE") {
                    format!("yt:list:{raw}")
                } else {
                    format!("al:{raw}")
                };
                let subtitle = if artist_names.trim().is_empty() {
                    "Альбом".to_string()
                } else {
                    format!("Альбом · {}", artist_names.trim())
                };
                let thumbnail = best_image(&album.images, 300).map(|i| i.url.clone());
                batch.push(RecentEntry {
                    kind: RecentKind::Album,
                    id,
                    title: name.to_string(),
                    subtitle,
                    thumbnail,
                    remote: true,
                    last_ms: 0,
                });
            }
        }
        if let Some(artist) = track.artists.first() {
            let raw = artist.id.trim();
            let name = artist.name.trim();
            if !raw.is_empty() && !name.is_empty() {
                let id = if raw.starts_with("UC") {
                    format!("yt:ch:{raw}")
                } else {
                    format!("ar:{raw}")
                };
                batch.push(RecentEntry {
                    kind: RecentKind::Artist,
                    id,
                    title: name.to_string(),
                    subtitle: "Исполнитель".to_string(),
                    thumbnail: None,
                    remote: true,
                    last_ms: 0,
                });
            }
        }
        self.record_recents(batch);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn photo_updates_only_the_matching_artist_without_reordering() {
        let mut list = ["ar:first", "ar:second"].map(|id| RecentEntry {
            kind: RecentKind::Artist,
            id: id.into(),
            title: id.into(),
            subtitle: String::new(),
            thumbnail: None,
            remote: true,
            last_ms: 123,
        });
        assert!(fill_photo(&mut list, "ar:second", "photo"));
        assert!(!fill_photo(&mut list, "ar:second", "late"));
        assert!(!fill_photo(&mut list, "ar:missing", "photo"));
        assert_eq!(list[0].id, "ar:first");
        assert_eq!(list[1].thumbnail.as_deref(), Some("photo"));
        assert_eq!(list[1].last_ms, 123);
    }

    #[test]
    fn upsert_dedupes_preserves_ep_and_moves_newest_first() {
        let mut list = Vec::new();
        assert!(upsert_entry(
            &mut list,
            RecentEntry {
                kind: RecentKind::Ep,
                id: "al:123".into(),
                title: "Test EP".into(),
                subtitle: "EP · Artist".into(),
                thumbnail: Some("https://img/ep".into()),
                remote: true,
                last_ms: 1000,
            },
            1000,
        ));
        assert!(upsert_entry(
            &mut list,
            RecentEntry {
                kind: RecentKind::Artist,
                id: "ar:art1".into(),
                title: "Artist".into(),
                subtitle: "Исполнитель".into(),
                thumbnail: None,
                remote: true,
                last_ms: 2000,
            },
            2000,
        ));
        assert_eq!(list[0].id, "ar:art1");
        assert!(upsert_entry(
            &mut list,
            RecentEntry {
                kind: RecentKind::Album,
                id: "123".into(),
                title: "Test EP".into(),
                subtitle: "Альбом · Artist".into(),
                thumbnail: None,
                remote: false,
                last_ms: 5000,
            },
            5000,
        ));
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].kind, RecentKind::Ep);
        assert_eq!(list[0].id, "123");
        assert!(!list[0].remote);
        assert_eq!(list[0].subtitle, "EP · Artist");
        assert_eq!(list[0].thumbnail.as_deref(), Some("https://img/ep"));
        assert_eq!(list[0].last_ms, 5000);
    }

    #[test]
    fn upsert_skips_rapid_identical_updates() {
        let mut list = Vec::new();
        let entry = RecentEntry {
            kind: RecentKind::Album,
            id: "al:abc".into(),
            title: "Album".into(),
            subtitle: "Альбом · A".into(),
            thumbnail: Some("https://img/a".into()),
            remote: true,
            last_ms: 10_000,
        };
        assert!(upsert_entry(&mut list, entry.clone(), 10_000));
        assert!(!upsert_entry(&mut list, entry, 10_500));
    }
}
