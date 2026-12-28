//! Manual versions share Room's audio_fallback_match rows with Android. There is
//! one row per (catalog, provider). A failed URL never removes a listener's pin.
use super::{AudioQuery, Playback, ProviderId, ProviderMatch, Track, is_youtube_video_id};
use crate::{App, AppError, AppResult};
use rusqlite::{Connection, params};
use std::sync::{Arc, atomic::Ordering};
use std::time::Duration;

const MANUAL: f64 = 10.0;

pub(super) fn key(id: &str) -> &str {
    id.strip_prefix("mfb:")
        .or_else(|| {
            id.strip_prefix("spotify:")
                .filter(|s| crate::songs::is_spotify_id(s))
        })
        .unwrap_or(id)
}

pub(super) fn direct(track: &Track) -> Option<ProviderMatch> {
    let id = key(&track.id);
    let (provider, raw) = if is_youtube_video_id(id) {
        (ProviderId::Youtube, id)
    } else {
        let (kind, raw) = id.strip_prefix("src:")?.split_once(':')?;
        let kind = ProviderId::from_name(kind)?;
        if raw.is_empty()
            || match kind {
                ProviderId::Soundcloud => !raw.bytes().all(|c| c.is_ascii_digit()),
                ProviderId::Youtube => !is_youtube_video_id(raw),
                ProviderId::Vk => drx_core::vk_exclusions::base(id).is_none(),
                ProviderId::Audius => !raw.bytes().all(|c| c.is_ascii_alphanumeric()),
                // The provider validates both the origin and the path before making a request.
                ProviderId::Bandcamp => false,
                _ => true,
            }
        {
            return None;
        }
        (kind, raw)
    };
    Some(ProviderMatch {
        provider,
        track_id: raw.to_owned(),
        title: track.title.clone(),
        artist: track.artist_names(),
        duration_ms: Some(track.duration_ms),
        confidence: 1.0,
        quality_kbps: None,
    })
}

pub(super) fn pinned(m: &ProviderMatch) -> bool {
    m.confidence >= MANUAL
}

fn catalog_id(c: &Connection, id: &str) -> String {
    let raw = key(id);
    crate::songs::catalog_id_of(c, raw).unwrap_or_else(|| raw.to_owned())
}

// The same track may appear as a catalog row or a linked video in another view.
// A video mapped to multiple albums belongs to its best (manual first) mapping.
fn related_keys(c: &Connection, catalog: &str) -> drx_core::Result<Vec<String>> {
    let mut keys = vec![catalog.to_owned()];
    let mut rows =
        c.prepare_cached("SELECT DISTINCT youtubeId FROM spotify_match WHERE spotifyId = ?1")?;
    for id in rows.query_map([catalog], |r| r.get::<_, Option<String>>(0))? {
        if let Some(id) = id?
            && is_youtube_video_id(&id)
            && catalog_id(c, &id) == catalog
            && id != catalog
        {
            keys.push(id);
        }
    }
    Ok(keys)
}

/// Android can keep a YouTube video as the row id of a matched catalog song.
pub(super) fn read(c: &Connection, id: &str) -> drx_core::Result<(String, Vec<ProviderMatch>)> {
    let catalog = catalog_id(c, id);
    let mut st = c.prepare_cached(
        "SELECT provider, providerTrackId, matchedTitle, matchedArtist, confidence, durationMs
         FROM audio_fallback_match WHERE catalogId = ?1
         ORDER BY confidence >= 10 DESC, selected DESC, matchedAt DESC, confidence DESC",
    )?;
    let mut out = Vec::new();
    let mut rows = st.query([&catalog])?;
    while let Some(r) = rows.next()? {
        let Some(provider) = ProviderId::from_name(&r.get::<_, String>(0)?) else {
            continue;
        };
        out.push(ProviderMatch {
            provider,
            track_id: r.get(1)?,
            title: r.get(2)?,
            artist: r.get(3)?,
            confidence: r.get(4)?,
            duration_ms: Some(r.get::<_, i64>(5)?.max(0) as u64),
            quality_kbps: None,
        });
    }
    Ok((catalog, out))
}

/// The check for a pin and the updates are in the same transaction. An older
/// network request completing after a manual choice cannot undo it.
fn save(
    c: &mut Connection,
    q: &AudioQuery,
    matches: &[ProviderMatch],
    winner: Option<&ProviderMatch>,
    manual: bool,
) -> drx_core::Result<()> {
    let Some(id) = q.catalog_id.as_deref() else {
        return Ok(());
    };
    let tx = c.transaction()?;
    if manual && winner.is_none() {
        // "Automatic" requests a fresh ranking, even when the previous winner
        // was automatic and is still present in the Android backup.
        tx.execute("DELETE FROM audio_fallback_match WHERE catalogId=?1", [id])?;
        tx.commit()?;
        return Ok(());
    }
    if manual {
        tx.execute(
            "DELETE FROM audio_fallback_match WHERE catalogId=?1 AND confidence>=?2",
            params![id, MANUAL],
        )?;
    }
    let has_pin: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM audio_fallback_match WHERE catalogId=?1 AND confidence>=?2)",
        params![id, MANUAL],
        |r| r.get(0),
    )?;
    if !has_pin {
        tx.execute(
            "UPDATE audio_fallback_match SET selected=0 WHERE catalogId=?1 AND selected<>0",
            [id],
        )?;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    for m in matches {
        tx.execute(
            "INSERT OR REPLACE INTO audio_fallback_match (catalogId,provider,providerTrackId,matchedTitle,matchedArtist,confidence,title,artists,album,durationMs,isrc,selected,matchedAt)
             SELECT ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13
             WHERE NOT EXISTS (SELECT 1 FROM audio_fallback_match WHERE catalogId=?1 AND provider=?2 AND confidence>=?14)",
             params![id, m.provider.name(), m.track_id, m.title, m.artist, if manual { MANUAL } else { m.confidence.min(1.0) },
                q.title, q.artists.join("\u{1f}"), q.album, q.duration_ms as i64, q.isrc, !has_pin && winner == Some(m), now, MANUAL])?;
    }
    tx.commit()?;
    Ok(())
}

impl Playback {
    pub(super) fn stored_matches(&self, id: &str) -> (String, Vec<ProviderMatch>) {
        let store = self.store.lock().expect("store").clone();
        let raw = id.to_owned();
        store
            .and_then(|s| s.call_blocking(move |c| read(c, &raw)).ok())
            .unwrap_or_else(|| (key(id).to_owned(), Vec::new()))
    }

    pub(super) fn store_matches(
        &self,
        q: &AudioQuery,
        matches: &[ProviderMatch],
        winner: &ProviderMatch,
        revision: u64,
    ) {
        let Some(store) = self.store.lock().expect("store").clone() else {
            return;
        };
        let (q, matches, winner) = (q.clone(), matches.to_vec(), winner.clone());
        let choices = self.choice_revision.clone();
        if let Err(e) = store.call_blocking(move |c| {
            if choices.load(Ordering::Acquire) != revision {
                return Ok(());
            }
            save(c, &q, &matches, Some(&winner), false)
        }) {
            tracing::warn!("could not save audio matches: {e}");
        }
    }

    fn apply_choice(self: &Arc<Self>, keys: &[String]) {
        let _gate = self.handoff.lock().expect("playback handoff");
        let matches = |id: &str| keys.iter().any(|k| k == key(id));
        self.invalidate_keys(keys);
        if self
            .prep
            .lock()
            .expect("prep")
            .as_ref()
            .is_some_and(|p| matches(&p.track_id))
        {
            self.drop_prep();
        }
        let (index, id) = {
            let queue = self.queue.lock().expect("queue");
            let Some(item) = queue.0.get(queue.1).filter(|p| matches(&p.track.id)) else {
                return;
            };
            (queue.1, item.track.id.clone())
        };
        let playing = {
            let current = self.now.borrow();
            if current.index != Some(index) || current.track.as_ref().is_none_or(|t| t.id != id) {
                return;
            }
            current.playing
        };
        if self
            .downloaded
            .lock()
            .expect("downloads")
            .contains_key(crate::downloads::canonical_id(&id).as_ref())
        {
            return;
        }
        let at = self
            .pending_start()
            .unwrap_or_else(|| self.clock().position_s);
        *self.start_at.lock().expect("start at") = Some((id, at));
        if playing {
            self.start_locked(index, false, None);
        } else if self.current_id.lock().expect("current").take().is_some() {
            // Leave a paused track paused. Resume will resolve the newly chosen stream.
            self.epoch.fetch_add(1, Ordering::AcqRel);
            self.drop_prep();
            if let Some(player) = self.player.lock().expect("player lock").as_ref() {
                player.stop();
            }
        }
    }
}

/// Keep provider ids and stream credentials out of the view model.
#[derive(Clone)]
pub struct AudioVersion {
    catalog: String,
    choice: ProviderMatch,
}

impl AudioVersion {
    pub fn provider(&self) -> &'static str {
        crate::content::SOURCES
            .iter()
            .find(|p| p.0 == self.choice.provider.name())
            .map(|p| p.2)
            .unwrap_or(self.choice.provider.name())
    }
    pub fn title(&self) -> &str {
        &self.choice.title
    }
    pub fn artist(&self) -> &str {
        &self.choice.artist
    }
    pub fn duration_ms(&self) -> u64 {
        self.choice.duration_ms.unwrap_or_default()
    }
    pub fn pinned(&self) -> bool {
        pinned(&self.choice)
    }
}

impl App {
    /// Only requested by the track menu. No extra searches in normal playback.
    pub async fn audio_versions(&self, id: &str) -> AppResult<Vec<AudioVersion>> {
        let track = self
            .known_track(id)
            .await
            .ok_or_else(|| AppError::Other("Трека больше нет в списке".into()))?;
        let raw = id.to_owned();
        let (catalog, stored) = self.store().call(move |c| read(c, &raw)).await?;
        let mut q = AudioQuery::from_track(&track);
        q.catalog_id = Some(catalog.clone());
        let providers = self
            .inner
            .playback
            .providers
            .lock()
            .expect("providers")
            .clone();
        let mut tasks = tokio::task::JoinSet::new();
        let mut versions = Vec::new();
        let direct = direct(&track);
        for p in providers.iter().filter(|p| p.is_ready()) {
            let from_store = stored.iter().find(|m| m.provider == p.id());
            let known = from_store
                .filter(|m| pinned(m))
                .or_else(|| direct.as_ref().filter(|m| m.provider == p.id()))
                .or(from_store);
            if let Some(m) = known {
                versions.push(m.clone());
                continue;
            }
            let (p, q) = (p.clone(), q.clone());
            tasks.spawn(async move {
                tokio::time::timeout(p.search_timeout().min(Duration::from_secs(4)), p.search(&q))
                    .await
                    .ok()?
                    .ok()?
            });
        }
        while let Some(result) = tasks.join_next().await {
            if let Ok(Some(m)) = result {
                versions.push(m);
            }
        }
        versions.sort_by_key(|m| {
            (
                !pinned(m),
                providers.iter().position(|p| p.id() == m.provider),
            )
        });
        Ok(versions
            .into_iter()
            .map(|choice| AudioVersion {
                catalog: catalog.clone(),
                choice,
            })
            .collect())
    }

    pub async fn choose_audio_version(
        &self,
        id: &str,
        version: Option<AudioVersion>,
    ) -> AppResult<()> {
        let track = self
            .known_track(id)
            .await
            .ok_or_else(|| AppError::Other("Не удалось найти трек".into()))?;
        let mut q = AudioQuery::from_track(&track);
        let raw = id.to_owned();
        let pb = &self.inner.playback;
        let revision = pb.choice_revision.clone();
        let related = self
            .store()
            .call(move |c| {
                let catalog = catalog_id(c, &raw);
                if version.as_ref().is_some_and(|v| v.catalog != catalog) {
                    return Ok(None);
                }
                let keys = related_keys(c, &catalog)?;
                q.catalog_id = Some(catalog);
                let chosen = version.map(|v| v.choice);
                save(c, &q, chosen.as_slice(), chosen.as_ref(), true)?;
                revision.fetch_add(1, Ordering::AcqRel);
                Ok(Some(keys))
            })
            .await?
            .ok_or_else(|| AppError::Other("Список версий изменился. Откройте его снова".into()))?;
        pb.apply_choice(&related);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
