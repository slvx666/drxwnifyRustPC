//! Concrete audio providers.

pub mod soundcloud;
pub mod vk;
pub mod youtube;
pub mod yt_browse;

pub mod audius;
pub mod bandcamp;

use crate::matcher::Candidate;
use crate::provider::{AudioQuery, AudioStream, ProviderError, ProviderId, ProviderMatch, ranked};
use drx_core::http::{Http, RequestBuilder};
use serde_json::Value;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Keep recent URLs (including the next prepared song) without retaining old
/// signed links for an entire session. Pruning only runs when the cache is full.
fn cache_stream(
    cache: &mut HashMap<String, (AudioStream, Instant)>,
    id: String,
    stream: AudioStream,
    ttl: Duration,
) {
    const LIMIT: usize = 96;
    if cache.len() >= LIMIT {
        cache.retain(|_, (_, at)| at.elapsed() < ttl);
        if cache.len() >= LIMIT
            && !cache.contains_key(&id)
            && let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, (_, at))| *at)
                .map(|(key, _)| key.clone())
        {
            cache.remove(&oldest);
        }
    }
    cache.insert(id, (stream, Instant::now()));
}

async fn public_json(
    http: &Http,
    request: RequestBuilder,
    service: &str,
) -> Result<Value, ProviderError> {
    http.send(request.timeout(Duration::from_secs(5)))
        .await
        .map_err(|e| ProviderError(format!("{service}: {e}")))?
        .json()
        .await
        .map_err(|e| ProviderError(format!("{service}: invalid JSON: {e}")))
}

fn public_match(
    provider: ProviderId,
    q: &AudioQuery,
    tracks: &[Candidate],
) -> Option<ProviderMatch> {
    let m = ranked(q, tracks, 3, 1).pop()?;
    let duration_ms = tracks.iter().find(|t| t.id == m.id)?.duration_s? as u64 * 1000;
    Some(ProviderMatch {
        provider,
        track_id: m.id,
        title: m.title,
        artist: m.artist,
        duration_ms: Some(duration_ms),
        confidence: m.score,
        quality_kbps: None,
    })
}

fn preview_title(title: &str) -> bool {
    title.split(|c: char| !c.is_alphanumeric()).any(|word| {
        matches!(
            word.to_lowercase().as_str(),
            "preview" | "snippet" | "teaser" | "превью"
        )
    })
}

#[cfg(test)]
fn test_query() -> AudioQuery {
    AudioQuery {
        catalog_id: None,
        title: "Awake".into(),
        artists: vec!["Tycho".into()],
        album: None,
        duration_ms: 284000,
        isrc: None,
        excluded: vec![],
    }
}

/// Upload metadata for direct source searches. A track URL is resolved only on playback.
pub struct SearchSong {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub duration_ms: u64,
    pub artwork: Option<String>,
    pub explicit: bool,
}

#[test]
fn stream_cache_prunes_expired_urls_and_enforces_a_bound() {
    let mut cache = HashMap::new();
    let stream = AudioStream {
        url: "https://example.test/a".into(),
        user_agent: None,
    };
    for index in 0..200 {
        cache_stream(
            &mut cache,
            index.to_string(),
            stream.clone(),
            Duration::from_secs(60),
        );
    }
    assert!(cache.len() < 100);
    assert!(cache.contains_key("199"));
    cache_stream(&mut cache, "new".into(), stream, Duration::ZERO);
    assert_eq!(cache.len(), 1);
}
