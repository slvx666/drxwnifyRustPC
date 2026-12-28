//! The listener's own playlists (Android `PlaylistEntity` / `PlaylistSongMap` and the DAO's `move`): create,
//! rename, delete, add tracks, take one out, move one up or down. Positions stay 0..n-1 in order. The phone's
//! automatic lists (`LP_LIKED`, `LP_MONTHLY_MOST`…) and imported ones that are not editable are left alone.
//! Own Spotify playlists take tracks too (the web player's `addToPlaylist`).

use crate::songs::{ensure_song, now_ms};
use crate::{App, AppError, AppResult};
use drx_catalog::model::{Source, Track};
use rusqlite::params;
use std::collections::HashSet;

/// A playlist a track can be put into («Добавить в плейлист…»).
#[derive(Debug, Clone, PartialEq)]
pub struct PlaylistChoice {
    /// The database id (`LP…`), or `sp:<playlist id>` for an own Spotify playlist.
    pub id: String,
    pub name: String,
    pub count: i64,
    pub cover: Option<String>,
    /// Every one of the tracks asked about is in it already.
    pub has_all: bool,
}

/// id, name, entries, own cover, first track's cover.
type ChoiceRow = (String, String, i64, Option<String>, Option<String>);

/// Snapshot of a list taken on request so page navigation cannot drop its tracks.
#[derive(Debug, Clone)]
pub enum ListSnapshot {
    Remote {
        tracks: Vec<Track>,
        exclude_id: Option<String>,
    },
    Local {
        spec: crate::ListSpec,
        exclude_id: Option<String>,
    },
}

/// Choice id of the playlist represented by `spec`, used to prevent adding a playlist into itself.
pub fn source_playlist_id(spec: &crate::ListSpec) -> Option<String> {
    match spec {
        crate::ListSpec::Playlist { id } => Some(id.clone()),
        crate::ListSpec::SpotifyPlaylist { id } => Some(format!("sp:{id}")),
        _ => None,
    }
}

fn track_dedup_key(id: &str) -> Option<String> {
    let key = crate::downloads::canonical_id(id);
    (!key.is_empty() && key.as_ref() != "mfb:").then(|| key.into_owned())
}

fn dedup_tracks(tracks: Vec<Track>) -> Vec<Track> {
    let mut seen = HashSet::with_capacity(tracks.len());
    tracks
        .into_iter()
        .filter(|t| track_dedup_key(&t.id).is_some_and(|k| seen.insert(k)))
        .collect()
}

/// A new playlist id, as `PlaylistEntity.generatePlaylistId()` ("LP" + 8 letters).
fn new_id() -> String {
    const LETTERS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let mut x =
        (now_ms() as u64).rotate_left(17) ^ 0x9E37_79B9_7F4A_7C15 ^ std::process::id() as u64;
    let mut s = String::from("LP");
    for _ in 0..8 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        s.push(LETTERS[(x % LETTERS.len() as u64) as usize] as char);
    }
    s
}

/// Can the listener change this database playlist?
pub fn is_editable_id(id: &str) -> bool {
    id.starts_with("LP") && !id.starts_with("LP_")
}

fn err(e: impl std::fmt::Display) -> AppError {
    AppError::Other(e.to_string())
}

impl App {
    /// A new empty playlist; `name` empty gives «Новый плейлист N» (pc/). Returns its id.
    pub async fn create_playlist(&self, name: &str) -> AppResult<String> {
        let name = name.trim().to_string();
        Ok(self
            .store()
            .call(move |c| {
                let name = if name.is_empty() {
                    let n: i64 = c.query_row(
                        "SELECT count(*) FROM playlist WHERE id LIKE 'LP%' AND id NOT LIKE 'LP\\_%' ESCAPE '\\'",
                        [],
                        |r| r.get(0),
                    )?;
                    format!("Новый плейлист {}", n + 1)
                } else {
                    name
                };
                let id = new_id();
                let now = now_ms();
                c.execute(
                    "INSERT INTO playlist (id, name, createdAt, lastUpdateTime, isEditable) VALUES (?1, ?2, ?3, ?3, 1)",
                    params![id, name, now],
                )?;
                Ok(id)
            })
            .await?)
    }

    pub async fn rename_playlist(&self, id: &str, name: &str) -> AppResult<()> {
        let (id, name) = (id.to_string(), name.trim().to_string());
        if name.is_empty() {
            return Err(err("пустое название"));
        }
        Ok(self
            .store()
            .call(move |c| {
                c.execute(
                    "UPDATE playlist SET name = ?2, lastUpdateTime = ?3 WHERE id = ?1",
                    params![id, name, now_ms()],
                )?;
                Ok(())
            })
            .await?)
    }

    /// Deletes a playlist and its entries (the songs stay in the library).
    pub async fn delete_playlist(&self, id: &str) -> AppResult<()> {
        let id = id.to_string();
        Ok(self
            .store()
            .call(move |c| {
                let tx = c.transaction()?;
                tx.execute("DELETE FROM playlist_song_map WHERE playlistId = ?1", [&id])?;
                tx.execute("DELETE FROM playlist WHERE id = ?1", [&id])?;
                tx.commit()?;
                Ok(())
            })
            .await?)
    }

    /// Captures a list's current remote rows (in memory) or local spec synchronously without blocking on I/O,
    /// so closing the handle on page navigation cannot lose tracks.
    pub fn list_snapshot(&self, handle: crate::ListHandle) -> AppResult<ListSnapshot> {
        let spec = self
            .inner
            .lists
            .spec(handle)
            .ok_or_else(|| AppError::Other("list is closed".into()))?;
        let exclude_id = source_playlist_id(&spec);
        if spec.is_remote() {
            let tracks = self
                .inner
                .remote
                .lock()
                .expect("remote")
                .get(&handle)
                .map(|rows| rows.iter().map(|p| p.track.clone()).collect())
                .unwrap_or_default();
            Ok(ListSnapshot::Remote {
                tracks: dedup_tracks(tracks),
                exclude_id,
            })
        } else {
            Ok(ListSnapshot::Local { spec, exclude_id })
        }
    }

    /// Loads all tracks of a captured snapshot (all rows for local lists, full captured vector for remote lists)
    /// without duplicates, paired with the playlist choice id to exclude (the list itself).
    pub async fn resolve_list_snapshot(
        &self,
        snapshot: ListSnapshot,
    ) -> AppResult<(Vec<Track>, Option<String>)> {
        match snapshot {
            ListSnapshot::Remote { tracks, exclude_id } => Ok((dedup_tracks(tracks), exclude_id)),
            ListSnapshot::Local { spec, exclude_id } => {
                let rows = self
                    .store()
                    .call(move |c| {
                        let n = crate::lists::count(c, &spec)?;
                        if n == 0 {
                            Ok(Vec::new())
                        } else {
                            crate::lists::rows(c, &spec, 0..n)
                        }
                    })
                    .await?;
                let tracks = dedup_tracks(
                    rows.into_iter()
                        .map(|r| crate::playable_of(r).track)
                        .collect(),
                );
                Ok((tracks, exclude_id))
            }
        }
    }

    /// Adds tracks at the end of a playlist (songs written into the library when they have no row). Returns how
    /// many were added; ones already in it are skipped.
    pub async fn add_to_playlist(&self, id: &str, tracks: Vec<Track>) -> AppResult<usize> {
        if let Some(sp_id) = id.strip_prefix("sp:") {
            return self.add_to_spotify_playlist(sp_id, &tracks).await;
        }
        let id = id.to_string();
        let tracks = dedup_tracks(tracks);
        Ok(self
            .store()
            .call(move |c| {
                let tx = c.transaction()?;
                let mut seen = HashSet::new();
                {
                    let mut existing = tx.prepare(
                        "SELECT songId FROM playlist_song_map WHERE playlistId = ?1",
                    )?;
                    for song_id in existing.query_map([&id], |r| r.get::<_, String>(0))?.flatten() {
                        if let Some(key) = track_dedup_key(&song_id) {
                            seen.insert(key);
                        }
                    }
                }
                let mut pos: i64 = tx.query_row(
                    "SELECT coalesce(max(position) + 1, 0) FROM playlist_song_map WHERE playlistId = ?1",
                    [&id],
                    |r| r.get(0),
                )?;
                let mut added = 0;
                for t in &tracks {
                    let Some(key) = track_dedup_key(&t.id) else {
                        continue;
                    };
                    if !seen.insert(key) {
                        continue;
                    }
                    let song = ensure_song(&tx, t)?;
                    tx.execute(
                        "INSERT INTO playlist_song_map (playlistId, songId, position) VALUES (?1, ?2, ?3)",
                        params![id, song, pos],
                    )?;
                    pos += 1;
                    added += 1;
                }
                if added > 0 {
                    tx.execute(
                        "UPDATE playlist SET lastUpdateTime = ?2 WHERE id = ?1",
                        params![id, now_ms()],
                    )?;
                }
                tx.commit()?;
                Ok(added)
            })
            .await?)
    }

    async fn add_to_spotify_playlist(
        &self,
        playlist_id: &str,
        tracks: &[Track],
    ) -> AppResult<usize> {
        let sp = self.spotify().ok_or_else(|| err("нет входа в Spotify"))?;
        let tracks = dedup_tracks(tracks.to_vec());
        if tracks.is_empty() {
            return Ok(0);
        }
        let song_ids: Vec<(String, String)> = tracks
            .iter()
            .map(|t| (crate::songs::song_id_of(&t.id), t.title.clone()))
            .collect();
        let resolved: Vec<(String, Option<String>)> = self
            .store()
            .call(move |c| {
                Ok(song_ids
                    .into_iter()
                    .map(|(song, title)| {
                        let cid = crate::songs::catalog_id_of(c, &song);
                        (title, cid)
                    })
                    .collect())
            })
            .await?;
        let mut uris = Vec::new();
        let mut seen = HashSet::new();
        for (title, cid) in resolved {
            match cid
                .filter(|c| Source::of_id(c) == Source::Spotify && crate::songs::is_spotify_id(c))
            {
                Some(c) => {
                    let uri = format!("spotify:track:{c}");
                    if seen.insert(uri.clone()) {
                        uris.push(uri);
                    }
                }
                None => return Err(err(format!("«{title}» нет в Spotify"))),
            }
        }
        if uris.is_empty() {
            return Ok(0);
        }
        // Skip tracks already present in the target Spotify playlist (and make chunked retries idempotent).
        let mut existing = HashSet::new();
        let mut offset = 0u32;
        loop {
            let page = sp
                .playlist_tracks(playlist_id, offset, 100)
                .await
                .map_err(err)?;
            let n = page.items.len() as u32;
            for t in page.items {
                if crate::songs::is_spotify_id(&t.id) {
                    existing.insert(format!("spotify:track:{}", t.id));
                }
            }
            offset = offset.saturating_add(n);
            if n == 0 || offset >= page.total {
                break;
            }
        }
        uris.retain(|u| !existing.contains(u));
        if uris.is_empty() {
            return Ok(0);
        }
        for chunk in uris.chunks(100) {
            sp.add_to_playlist(playlist_id, chunk).await.map_err(err)?;
        }
        Ok(uris.len())
    }

    /// Takes the entry at `position` out of a playlist; the ones after it move up.
    pub async fn remove_from_playlist(&self, id: &str, position: i64) -> AppResult<()> {
        let id = id.to_string();
        Ok(self
            .store()
            .call(move |c| {
                let tx = c.transaction()?;
                tx.execute(
                    "DELETE FROM playlist_song_map WHERE playlistId = ?1 AND position = ?2",
                    params![id, position],
                )?;
                tx.execute(
                    "UPDATE playlist_song_map SET position = position - 1 WHERE playlistId = ?1 AND position > ?2",
                    params![id, position],
                )?;
                tx.execute(
                    "UPDATE playlist SET lastUpdateTime = ?2 WHERE id = ?1",
                    params![id, now_ms()],
                )?;
                tx.commit()?;
                Ok(())
            })
            .await?)
    }

    /// Moves an entry from one position to another (DatabaseDao.move); the ones between shift by one.
    pub async fn move_in_playlist(&self, id: &str, from: i64, to: i64) -> AppResult<()> {
        if from == to {
            return Ok(());
        }
        let id = id.to_string();
        Ok(self
            .store()
            .call(move |c| {
                let tx = c.transaction()?;
                // The playlist may have changed while a pointer was held. Never
                // shift rows unless both the source and destination still exist.
                let valid = tx.query_row(
                    "SELECT count(DISTINCT position)=2 FROM playlist_song_map
                     WHERE playlistId=?1 AND position IN (?2,?3)",
                    params![id, from, to],
                    |r| r.get::<_, bool>(0),
                )?;
                if !valid || from < 0 || to < 0 {
                    return Ok(());
                }
                tx.execute(
                    "UPDATE playlist_song_map SET position =
                         CASE WHEN position = ?2 THEN ?3
                              WHEN ?2 < ?3 THEN position - 1
                              ELSE position + 1 END
                     WHERE playlistId = ?1 AND position BETWEEN min(?2, ?3) AND max(?2, ?3)",
                    params![id, from, to],
                )?;
                tx.execute(
                    "UPDATE playlist SET lastUpdateTime = ?2 WHERE id = ?1",
                    params![id, now_ms()],
                )?;
                tx.commit()?;
                Ok(())
            })
            .await?)
    }

    /// Own database playlists a track list can go into, newest change first (no network).
    pub async fn local_playlist_choices(&self, track_ids: Vec<String>) -> Vec<PlaylistChoice> {
        let wanted: Vec<String> = {
            let mut seen = HashSet::new();
            track_ids
                .iter()
                .filter_map(|t| track_dedup_key(t))
                .filter(|k| seen.insert(k.clone()))
                .collect()
        };
        let covers = self.inner.profile.covers_dir();
        self.store()
            .call(move |c| {
                let mut st = c.prepare(&format!(
                    "SELECT p.id, p.name, (SELECT count(*) FROM playlist_song_map m WHERE m.playlistId = p.id),
                            p.thumbnailUrl, {first}
                     FROM playlist p
                     WHERE p.id LIKE 'LP%' AND p.id NOT LIKE 'LP\\_%' ESCAPE '\\' AND p.isEditable = 1
                     ORDER BY coalesce(p.lastUpdateTime, p.createdAt, 0) DESC",
                    first = crate::PLAYLIST_FIRST_COVER
                ))?;
                let rows: Vec<ChoiceRow> = st
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
                    .flatten()
                    .collect();
                let mut songs_in =
                    c.prepare("SELECT songId FROM playlist_song_map WHERE playlistId = ?1")?;
                Ok(rows
                    .into_iter()
                    .map(|(id, name, count, own, first)| {
                        let has_all = if wanted.is_empty() || count < wanted.len() as i64 {
                            false
                        } else {
                            let have: HashSet<String> = songs_in
                                .query_map([&id], |r| r.get::<_, String>(0))
                                .map(|it| {
                                    it.flatten()
                                        .filter_map(|sid| track_dedup_key(&sid))
                                        .collect()
                                })
                                .unwrap_or_default();
                            wanted.iter().all(|k| have.contains(k))
                        };
                        PlaylistChoice {
                            cover: crate::playlist_cover(&covers, own, first),
                            id,
                            name,
                            count,
                            has_all,
                        }
                    })
                    .collect::<Vec<_>>())
            })
            .await
            .unwrap_or_default()
    }

    /// The listener's own Spotify playlists (network).
    pub async fn spotify_playlist_choices(&self) -> Vec<PlaylistChoice> {
        self.own_spotify_playlists().await
    }

    /// The playlists a track can go into, newest change first: own database playlists, then own Spotify ones.
    pub async fn playlist_choices(&self, track_ids: Vec<String>) -> Vec<PlaylistChoice> {
        let mut out = self.local_playlist_choices(track_ids).await;
        out.extend(self.spotify_playlist_choices().await);
        out
    }

    /// The listener's own Spotify playlists (from the library panel's account lists).
    async fn own_spotify_playlists(&self) -> Vec<PlaylistChoice> {
        let Some(sp) = self.spotify() else {
            return Vec::new();
        };
        let Ok(me) = sp.me().await else {
            return Vec::new();
        };
        let me_name = me.name.unwrap_or_default();
        let Ok(page) = sp.my_playlists(0, 50).await else {
            return Vec::new();
        };
        page.items
            .into_iter()
            .filter(|p| !me_name.is_empty() && p.owner.as_deref() == Some(me_name.as_str()))
            .map(|p| PlaylistChoice {
                id: format!("sp:{}", p.id),
                cover: drx_catalog::model::best_image(&p.images, 120).map(|i| i.url.clone()),
                count: p.total as i64,
                name: p.name,
                has_all: false,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EditionProfile;
    use drx_catalog::model::ArtistRef;
    use drx_core::paths::Profile;

    fn track(id: &str) -> Track {
        Track {
            id: id.into(),
            title: format!("Song {id}"),
            artists: vec![ArtistRef {
                id: String::new(),
                name: "Band".into(),
            }],
            album: None,
            duration_ms: 180_000,
            isrc: None,
            explicit: false,
            plays: None,
        }
    }

    #[test]
    fn edit_a_playlist() {
        let dir = tempfile::tempdir().unwrap();
        let app = App::start(Profile::at(dir.path()), EditionProfile::mini()).unwrap();
        let rt = app.runtime();
        let id = rt.block_on(app.create_playlist("")).unwrap();
        assert!(is_editable_id(&id));
        let tracks = vec![track("a"), track("b"), track("c"), track("d")];
        assert_eq!(
            rt.block_on(app.add_to_playlist(&id, tracks.clone()))
                .unwrap(),
            4
        );
        // Already there: skipped.
        assert_eq!(
            rt.block_on(app.add_to_playlist(&id, vec![track("b")]))
                .unwrap(),
            0
        );
        let order = |app: &App| {
            let id = id.clone();
            app.runtime()
                .block_on(app.store().call(move |c| {
                    let mut st = c.prepare("SELECT songId, position FROM playlist_song_map WHERE playlistId = ?1 ORDER BY position")?;
                    let v: Vec<(String, i64)> = st.query_map([&id], |r| Ok((r.get(0)?, r.get(1)?)))?.flatten().collect();
                    Ok(v)
                }))
                .unwrap()
        };
        let ids = |v: Vec<(String, i64)>| {
            v.into_iter()
                .map(|(s, _)| s.trim_start_matches("mfb:").to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(order(&app)), ["a", "b", "c", "d"]);
        rt.block_on(app.move_in_playlist(&id, 3, 0)).unwrap();
        assert_eq!(ids(order(&app)), ["d", "a", "b", "c"]);
        rt.block_on(app.move_in_playlist(&id, 1, 2)).unwrap();
        assert_eq!(ids(order(&app)), ["d", "b", "a", "c"]);
        rt.block_on(app.remove_from_playlist(&id, 1)).unwrap();
        let after = order(&app);
        assert_eq!(after.iter().map(|(_, p)| *p).collect::<Vec<_>>(), [0, 1, 2]);
        assert_eq!(ids(after), ["d", "a", "c"]);
        rt.block_on(app.rename_playlist(&id, "Мой")).unwrap();
        let choices = rt.block_on(app.playlist_choices(vec!["a".into()]));
        assert_eq!(choices.len(), 1);
        assert_eq!(
            (
                choices[0].name.as_str(),
                choices[0].count,
                choices[0].has_all
            ),
            ("Мой", 3, true)
        );
        rt.block_on(app.delete_playlist(&id)).unwrap();
        assert!(rt.block_on(app.playlist_choices(Vec::new())).is_empty());
    }

    #[test]
    fn editable_ids() {
        assert!(is_editable_id("LPjRBmJyTs"));
        assert!(!is_editable_id("LP_MONTHLY_MOST"));
        assert!(!is_editable_id("RDCLAK5uy"));
    }

    #[test]
    fn source_playlist_id_matches_local_and_spotify() {
        assert_eq!(
            source_playlist_id(&crate::ListSpec::Playlist { id: "LPabc".into() }),
            Some("LPabc".into())
        );
        assert_eq!(
            source_playlist_id(&crate::ListSpec::SpotifyPlaylist { id: "sp123".into() }),
            Some("sp:sp123".into())
        );
        assert_eq!(source_playlist_id(&crate::ListSpec::LikedSongs), None);
        assert_eq!(source_playlist_id(&crate::ListSpec::SpotifyLiked), None);
        assert_eq!(
            source_playlist_id(&crate::ListSpec::Album { id: "a".into() }),
            None
        );
    }

    #[test]
    fn dedup_tracks_collapses_aliases_and_drops_empty() {
        let sp = "0tu9Ra97hNCaD20tw93xQu";
        let out = dedup_tracks(vec![
            track(""),
            track("mfb:"),
            track(sp),
            track(&format!("mfb:{sp}")),
            track(&format!("spotify:{sp}")),
            track("src:VK:10_20_k1"),
            track("mfb:src:VK:10_20_k2"),
            track("ok"),
            track("ok"),
        ]);
        let ids: Vec<&str> = out.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, [sp, "src:VK:10_20_k1", "ok"]);
    }

    #[test]
    fn list_snapshot_survives_close_and_loads_all_deduped_tracks() {
        let dir = tempfile::tempdir().unwrap();
        let app = App::start(Profile::at(dir.path()), EditionProfile::mini()).unwrap();
        let rt = app.runtime();
        let src_id = rt.block_on(app.create_playlist("Источник")).unwrap();
        let dst_id = rt.block_on(app.create_playlist("Цель")).unwrap();

        let sp = "0tu9Ra97hNCaD20tw93xQu";
        let mut batch: Vec<Track> = (0..73).map(|i| track(&format!("t{i:03}"))).collect();
        batch.push(track(sp));
        batch.push(track("src:VK:10_20_k1"));
        assert_eq!(
            rt.block_on(app.add_to_playlist(&src_id, batch)).unwrap(),
            75
        );

        // Local snapshot keeps all 75 rows (>64 page) even after closing the handle.
        let h = app.open_list(crate::ListSpec::Playlist { id: src_id.clone() });
        let snap = app.list_snapshot(h).unwrap();
        app.close_list(h);
        let (tracks, exclude_id) = rt.block_on(app.resolve_list_snapshot(snap)).unwrap();
        assert_eq!(exclude_id.as_deref(), Some(src_id.as_str()));
        assert_eq!(tracks.len(), 75);

        // Local choices detect canonical aliases without network.
        let alias_check =
            rt.block_on(app.local_playlist_choices(vec![
                format!("spotify:{sp}"),
                "mfb:src:VK:10_20_k2".into(),
            ]));
        let src_choice = alias_check.iter().find(|c| c.id == src_id).unwrap();
        let dst_choice = alias_check.iter().find(|c| c.id == dst_id).unwrap();
        assert!(src_choice.has_all);
        assert!(!dst_choice.has_all);

        // Adding all tracks copies all 75, and repeating or passing aliases adds 0.
        assert_eq!(
            rt.block_on(app.add_to_playlist(&dst_id, tracks.clone()))
                .unwrap(),
            75
        );
        assert_eq!(
            rt.block_on(app.add_to_playlist(&dst_id, tracks)).unwrap(),
            0
        );
        assert_eq!(
            rt.block_on(app.add_to_playlist(
                &dst_id,
                vec![
                    track(&format!("spotify:{sp}")),
                    track("mfb:src:VK:10_20_k9"),
                ],
            ))
            .unwrap(),
            0
        );

        // Remote snapshot preserves tracks and self-exclusion after closing the handle.
        let rh = app.open_list(crate::ListSpec::SpotifyPlaylist { id: "pl1".into() });
        app.set_rows(
            rh,
            vec![
                crate::playback::Playable {
                    track: track(sp),
                    url: None,
                },
                crate::playback::Playable {
                    track: track(&format!("mfb:{sp}")),
                    url: None,
                },
                crate::playback::Playable {
                    track: track("src:VK:10_20_k1"),
                    url: None,
                },
                crate::playback::Playable {
                    track: track("src:VK:10_20_k2"),
                    url: None,
                },
            ],
            1,
        );
        let rsnap = app.list_snapshot(rh).unwrap();
        app.close_list(rh);
        let (rtracks, rexclude) = rt.block_on(app.resolve_list_snapshot(rsnap)).unwrap();
        assert_eq!(rexclude.as_deref(), Some("sp:pl1"));
        assert_eq!(rtracks.len(), 2);
    }
}
