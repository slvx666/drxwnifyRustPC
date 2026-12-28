//! Resolve *and open* a stream before committing to a provider. Stale URLs, a
//! rejected first range or a bad playlist fall through to the other sources.
use super::{
    AudioProvider, AudioQuery, AudioStream, Playable, Playback, ProviderId, ProviderMatch, versions,
};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

const CACHE_SIZE: usize = 128;
const CACHE_TTL: Duration = Duration::from_secs(30 * 60);
const RESOLUTION_BUDGET: Duration = Duration::from_secs(15);
const ONE_STREAM: Duration = Duration::from_secs(4);

#[derive(Clone)]
pub(super) struct Cached {
    pub choice: ProviderMatch,
    stream: AudioStream,
    gain: f32,
    at: Instant,
}

// Unlike a confirmed stream this is a single, short-lived, unchecked URL.
// It is consumed once and can neither mask a pin nor write a database match.
pub(super) struct Hint {
    key: String,
    choice: ProviderMatch,
    stream: AudioStream,
    at: Instant,
}

impl Playback {
    pub(super) fn invalidate_keys(&self, keys: &[String]) {
        let mut cache = self.resolved_streams.lock().expect("streams");
        for key in keys {
            cache.remove(key);
        }
        drop(cache);
        let mut hint = self.hint.lock().expect("stream hint");
        if hint.as_ref().is_some_and(|h| keys.contains(&h.key)) {
            hint.take();
        }
    }

    pub(super) fn cancel_prefetch(&self) {
        if let Some(task) = self.prefetch.lock().expect("prefetch").take() {
            task.abort();
        }
    }

    /// Keep a single speculative lookup on Tokio. Never reserve a blocking
    /// worker or download audio while waiting for the listener to skip.
    pub fn trigger_prefetch(self: &Arc<Self>) {
        self.cancel_prefetch();
        if self.hold_next.load(Ordering::Acquire) || !self.now.borrow().playing {
            return;
        }
        let Some((_, _, next)) = self.natural_next() else {
            return;
        };
        let key = versions::key(&next.track.id).to_owned();
        if next.url.is_some()
            || self
                .downloaded
                .lock()
                .expect("downloads")
                .contains_key(crate::downloads::canonical_id(&next.track.id).as_ref())
            || self
                .resolved_streams
                .lock()
                .expect("streams")
                .get(&key)
                .is_some_and(|s| s.at.elapsed() < CACHE_TTL)
        {
            return;
        }
        let generation = self.epoch.load(Ordering::Acquire);
        let revision = self.stream_revision.load(Ordering::Acquire);
        let choices = self.choice_revision.load(Ordering::Acquire);
        let weak = Arc::downgrade(self);
        let task = self.handle.spawn(async move {
            tokio::time::sleep(Duration::from_millis(600)).await;
            let Some(pb) = weak.upgrade() else { return };
            let active = || {
                pb.epoch.load(Ordering::Acquire) == generation
                    && pb.stream_revision.load(Ordering::Acquire) == revision
                    && !pb.hold_next.load(Ordering::Acquire)
                    && pb.now.borrow().playing
                    && pb
                        .natural_next()
                        .is_some_and(|(_, _, n)| n.track.id == next.track.id)
            };
            if !active() {
                return;
            }
            let store = pb.store.lock().expect("store").clone();
            let Some(store) = store else {
                return;
            };
            let id = next.track.id.clone();
            let Ok((catalog, known)) = store.call(move |c| versions::read(c, &id)).await else {
                return;
            };
            let providers = pb
                .providers
                .lock()
                .expect("providers")
                .iter()
                .filter(|p| p.is_ready())
                .cloned()
                .collect::<Vec<_>>();
            if !active() || providers.is_empty() {
                return;
            }
            let mut query = AudioQuery::from_track(&next.track);
            query.catalog_id = Some(catalog);
            let mode = pb.pick_mode.lock().expect("pick mode").0;
            let order: Vec<_> = providers.iter().map(|p| p.id()).collect();
            let choice = known
                .iter()
                .find(|m| versions::pinned(m))
                .cloned()
                .or_else(|| versions::direct(&next.track))
                .or_else(|| known.iter().find(|m| order.contains(&m.provider)).cloned());
            let choice = if let Some(m) = choice {
                m
            } else {
                let found =
                    drx_resolver::parallel::resolve_with_mode(&query, &providers, &order, mode)
                        .await;
                let Some(m) = found.winner else { return };
                m
            };
            let Some(provider) = providers.iter().find(|p| p.id() == choice.provider) else {
                return;
            };
            if !active() {
                return;
            }
            let Ok(Ok(Some(stream))) =
                tokio::time::timeout(ONE_STREAM, provider.stream(&query, &choice)).await
            else {
                return;
            };
            if active() {
                let mut hint = pb.hint.lock().expect("stream hint");
                if pb.choice_revision.load(Ordering::Acquire) == choices
                    && pb.stream_revision.load(Ordering::Acquire) == revision
                {
                    *hint = Some(Hint {
                        key,
                        choice,
                        stream,
                        at: Instant::now(),
                    });
                }
            }
        });
        *self.prefetch.lock().expect("prefetch") = Some(task);
    }

    #[cfg(test)]
    pub(super) fn with_stream<T>(
        &self,
        item: &Playable,
        open: impl FnMut(&AudioStream, f32) -> Result<T, String>,
    ) -> Result<T, String> {
        self.resolve_while(item, || true, None, open)
    }

    pub(super) fn resolve_while<T>(
        &self,
        item: &Playable,
        current: impl Fn() -> bool,
        skip: Option<&ProviderMatch>,
        mut open: impl FnMut(&AudioStream, f32) -> Result<T, String>,
    ) -> Result<T, String> {
        let started = Instant::now();
        let revision = self.stream_revision.load(Ordering::Acquire);
        let choices = self.choice_revision.load(Ordering::Acquire);
        let active = || current() && self.stream_revision.load(Ordering::Acquire) == revision;
        if !active() {
            return Err("cancelled".into());
        }
        let providers = self
            .providers
            .lock()
            .expect("providers")
            .iter()
            .filter(|p| p.is_ready())
            .cloned()
            .collect::<Vec<_>>();
        let by_id = |id| providers.iter().find(|p| p.id() == id);
        let track = &item.track;
        let key = versions::key(&track.id);
        let hot = self
            .resolved_streams
            .lock()
            .expect("streams")
            .get(key)
            .filter(|s| s.at.elapsed() < CACHE_TTL)
            .cloned();
        let mut last_error = None;
        let mut rejected = Vec::<String>::new();
        let same = |m: &ProviderMatch, other: &ProviderMatch| {
            m.provider == other.provider && m.track_id == other.track_id
        };
        let hot = hot.filter(|h| !skip.is_some_and(|s| same(s, &h.choice)));
        if let Some(hit) = &hot
            && let Some(provider) = by_id(hit.choice.provider)
        {
            match open(&hit.stream, hit.gain) {
                Ok(value) if active() => return Ok(value),
                Ok(_) => return Err("cancelled".into()),
                Err(e) => {
                    if !active() {
                        return Err("cancelled".into());
                    }
                    rejected.push(hit.stream.url.clone());
                    last_error = Some(e);
                    provider.invalidate(&hit.choice.track_id);
                    let mut cache = self.resolved_streams.lock().expect("streams");
                    if cache.get(key).is_some_and(|s| s.at == hit.at) {
                        cache.remove(key);
                    }
                }
            }
        }
        if !active() {
            return Err("cancelled".into());
        }
        let (catalog, stored) = self.stored_matches(&track.id);
        let mut q = AudioQuery::from_track(track);
        q.catalog_id = Some(catalog);
        let direct = versions::direct(track);
        let pin = stored.iter().find(|m| versions::pinned(m));
        let order: Vec<_> = providers.iter().map(|p| p.id()).collect();
        let mode = self.pick_mode.lock().expect("pick mode").0;
        let hint = {
            let mut hint = self.hint.lock().expect("stream hint");
            if hint.as_ref().is_some_and(|h| h.key == key) {
                hint.take()
            } else {
                None
            }
        }
        .filter(|h| {
            h.at.elapsed() < Duration::from_secs(300) && pin.is_none_or(|p| same(&h.choice, p))
        });
        let mut tried = Vec::new();
        if let Some(m) = skip {
            tried.push((m.provider, &m.track_id));
        }
        let mut failed = Vec::new();
        let mut failed_pin = false;
        let remaining = || RESOLUTION_BUDGET.saturating_sub(started.elapsed());
        let mut attempt = |m: &ProviderMatch,
                           provider: &Arc<dyn AudioProvider>,
                           ready: Option<AudioStream>,
                           error: &mut Option<String>|
         -> Option<T> {
            if remaining().is_zero() || !active() {
                return None;
            }
            let stream = match ready {
                Some(stream) => stream,
                None => self.handle.block_on(async {
                    tokio::time::timeout(remaining().min(ONE_STREAM), provider.stream(&q, m))
                        .await
                        .ok()?
                        .ok()?
                })?,
            };
            let gain = drx_audio::dsp::normalization_gain(provider.loudness_db(&m.track_id));
            if !active() || rejected.contains(&stream.url) {
                return None;
            }
            match open(&stream, gain) {
                Ok(value) => {
                    let mut cache = self.resolved_streams.lock().expect("streams");
                    if !active() {
                        return None;
                    }
                    if self.choice_revision.load(Ordering::Acquire) == choices {
                        if cache.len() >= CACHE_SIZE
                            && let Some(oldest) = cache
                                .iter()
                                .min_by_key(|(_, s)| s.at)
                                .map(|(k, _)| k.clone())
                        {
                            cache.remove(&oldest);
                        }
                        // A temporary fallback must not indefinitely mask a manual preference.
                        let at = if pin.is_some() && !versions::pinned(m) {
                            Instant::now()
                                .checked_sub(CACHE_TTL - Duration::from_secs(20))
                                .unwrap_or_else(Instant::now)
                        } else {
                            Instant::now()
                        };
                        cache.insert(
                            key.to_owned(),
                            Cached {
                                choice: m.clone(),
                                stream,
                                gain,
                                at,
                            },
                        );
                    }
                    Some(value)
                }
                Err(e) => {
                    if active() {
                        rejected.push(stream.url);
                        provider.invalidate(&m.track_id);
                        *error = Some(e);
                    }
                    None
                }
            }
        };
        if let Some(h) = &hint
            && !skip.is_some_and(|s| same(&h.choice, s))
            && let Some(provider) = by_id(h.choice.provider)
            && let Some(value) =
                attempt(&h.choice, provider, Some(h.stream.clone()), &mut last_error)
        {
            if active() && pin.is_none() && direct.is_none() && stored.is_empty() {
                self.store_matches(&q, std::slice::from_ref(&h.choice), &h.choice, choices);
            }
            return Ok(value);
        }
        // A re-open after a cached failure always goes through the provider for a fresh URL.
        for m in pin
            .into_iter()
            .chain(direct.as_ref())
            .chain(hot.as_ref().map(|s| &s.choice))
            .chain(&stored)
        {
            let Some(provider) = by_id(m.provider) else {
                continue;
            };
            if tried.contains(&(m.provider, &m.track_id)) {
                continue;
            }
            tried.push((m.provider, &m.track_id));
            if !versions::pinned(m)
                && direct.as_ref() == Some(m)
                && let Some(url) = item.url.as_deref().filter(|url| !url.is_empty())
                && !hot.as_ref().is_some_and(|s| s.stream.url == url)
                && let Some(value) = attempt(
                    m,
                    provider,
                    Some(AudioStream {
                        url: url.to_owned(),
                        user_agent: (m.provider == ProviderId::Vk)
                            .then_some(drx_catalog::vk::CLIENT_USER_AGENT),
                    }),
                    &mut last_error,
                )
            {
                return Ok(value);
            }
            if let Some(value) = attempt(m, provider, None, &mut last_error) {
                return Ok(value);
            }
            failed_pin |= versions::pinned(m);
            if remaining().is_zero() {
                break;
            }
        }

        // A fast winner may have cancelled slower searches. If its URL fails,
        // re-race only the still untried providers, sharing a single deadline.
        while !remaining().is_zero() && active() {
            let pool: Vec<_> = providers
                .iter()
                .filter(|p| !failed.contains(&p.id()))
                .cloned()
                .collect();
            if pool.is_empty() {
                break;
            }
            let mut query = q.clone();
            query.excluded = tried.iter().map(|(_, id)| (*id).clone()).collect();
            let Ok(out) = self.handle.block_on(async {
                tokio::time::timeout(
                    remaining(),
                    drx_resolver::parallel::resolve_with_mode(&query, &pool, &order, mode),
                )
                .await
            }) else {
                break;
            };
            if out.matches.is_empty() {
                break;
            }
            let previous = failed.len();
            for m in &out.matches {
                let Some(provider) = by_id(m.provider) else {
                    continue;
                };
                if failed.contains(&m.provider) {
                    continue;
                }
                failed.push(m.provider);
                if tried.contains(&(m.provider, &m.track_id)) {
                    continue;
                }
                if let Some(value) = attempt(m, provider, None, &mut last_error) {
                    if active() {
                        self.store_matches(&q, &out.matches, m, choices);
                    }
                    return Ok(value);
                }
            }
            if previous == failed.len() {
                break;
            }
        }
        if !active() {
            Err("cancelled".into())
        } else if providers.is_empty() {
            Err("Нет доступных источников. Проверьте раздел «Источники» в настройках".into())
        } else if remaining().is_zero() {
            Err("Источники не ответили вовремя. Попробуйте ещё раз".into())
        } else if last_error.is_some() || failed_pin {
            Err("Не удалось открыть аудио. Выберите другую версию трека".into())
        } else {
            Err("Трек не найден в доступных источниках".into())
        }
    }
}
