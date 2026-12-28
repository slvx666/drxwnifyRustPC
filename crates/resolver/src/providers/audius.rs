//! Anonymous Audius search and playback via the public v1 API.
use super::{SearchSong, preview_title, public_json, public_match};
use crate::matcher::Candidate;
use crate::provider::{
    AudioProvider, AudioQuery, AudioStream, ProviderError, ProviderId, ProviderMatch,
};
use drx_core::http::{Http, Method};
use serde_json::Value;
use std::collections::HashSet;
use std::time::Duration;

const TRACKS: &str = "https://api.audius.co/v1/tracks";
const MAX_ID_LEN: usize = 64;
const MAX_SCAN: usize = 100;
const MAX_URL_LEN: usize = 2048;
pub struct Audius(Http);
impl Audius {
    pub fn new(http: Http) -> Self {
        Self(http)
    }

    async fn lookup(&self, text: &str) -> Result<Value, ProviderError> {
        let req = self
            .0
            .request(Method::GET, &format!("{TRACKS}/search"))
            .query(&[("query", text), ("limit", "25")]);
        let json = public_json(&self.0, req, "Audius").await?;
        if !json["data"].is_array() {
            return Err(ProviderError("Audius: missing search data".into()));
        }
        Ok(json)
    }

    pub async fn search_songs(&self, text: &str) -> Result<Vec<SearchSong>, ProviderError> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(Vec::new());
        }
        let json = self.lookup(text).await?;
        Ok(collect_search_songs(&json))
    }

    async fn track(&self, id: &str) -> Result<Option<Value>, ProviderError> {
        if !valid_id(id) {
            return Ok(None);
        }
        let req = self.0.request(Method::GET, &format!("{TRACKS}/{id}"));
        let mut json = public_json(&self.0, req, "Audius").await?;
        let data = json
            .get_mut("data")
            .ok_or_else(|| ProviderError("Audius: missing track data".into()))?;
        Ok((data["id"] == id).then(|| data.take()))
    }

    pub async fn song(&self, id: &str) -> Result<Option<SearchSong>, ProviderError> {
        Ok(self.track(id).await?.as_ref().and_then(search_song))
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_ID_LEN && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn safe_https_url(url: &str) -> bool {
    url.starts_with("https://")
        && url.len() <= MAX_URL_LEN
        && !url
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
}

fn collect_search_songs(json: &Value) -> Vec<SearchSong> {
    let mut seen = HashSet::new();
    json["data"]
        .as_array()
        .into_iter()
        .flatten()
        .take(MAX_SCAN)
        .filter_map(search_song)
        .filter(|song| seen.insert(song.id.clone()))
        .take(25)
        .collect()
}

fn parse(t: &Value) -> Option<Candidate> {
    let id = t["id"].as_str()?;
    let title = t["title"].as_str()?.trim();
    let artist = t["user"]["name"].as_str()?.trim();
    let seconds = t["duration"].as_i64()?;
    if !valid_id(id)
        || title.is_empty()
        || artist.is_empty()
        || preview_title(title)
        || !(1..=i32::MAX as i64).contains(&seconds)
        || t["is_streamable"] != true
        || t["is_available"] != true
        || t["access"]["stream"] != true
        || t["is_stream_gated"] != false
        || !t["stream_conditions"].is_null()
        || t["is_unlisted"] != false
        || t["is_delete"] != false
        || t["is_scheduled_release"] == true
        || t["is_preview"] == true
        || !t["preview_cid"].is_null()
    {
        return None;
    }
    Some(Candidate {
        id: id.into(),
        title: title.into(),
        artist: artist.into(),
        duration_s: Some(seconds),
        is_video: false,
    })
}

fn search_song(row: &Value) -> Option<SearchSong> {
    let c = parse(row)?;
    Some(SearchSong {
        id: c.id,
        title: c.title,
        artist: c.artist,
        duration_ms: c.duration_s? as u64 * 1000,
        artwork: ["480x480", "150x150"]
            .into_iter()
            .filter_map(|size| row["artwork"][size].as_str())
            .find(|url| safe_https_url(url))
            .map(str::to_owned),
        explicit: row["is_explicit"] == true || row["explicit"] == true,
    })
}

#[async_trait::async_trait]
impl AudioProvider for Audius {
    fn id(&self) -> ProviderId {
        ProviderId::Audius
    }
    fn search_timeout(&self) -> Duration {
        Duration::from_secs(6)
    }
    async fn search(&self, q: &AudioQuery) -> Result<Option<ProviderMatch>, ProviderError> {
        let text = q.search_text();
        if text.trim().is_empty() {
            return Ok(None);
        }
        let json = self.lookup(text.trim()).await?;
        let tracks: Vec<_> = json["data"]
            .as_array()
            .into_iter()
            .flatten()
            .take(MAX_SCAN)
            .filter_map(parse)
            .collect();
        Ok(public_match(self.id(), q, &tracks))
    }
    async fn stream(
        &self,
        q: &AudioQuery,
        m: &ProviderMatch,
    ) -> Result<Option<AudioStream>, ProviderError> {
        if m.provider != self.id() {
            return Ok(None);
        }
        let Some(track) = self.track(&m.track_id).await?.as_ref().and_then(parse) else {
            return Ok(None);
        };
        if public_match(self.id(), q, &[track]).is_none() {
            return Ok(None);
        }
        Ok(Some(AudioStream {
            url: format!("{TRACKS}/{}/stream", m.track_id),
            user_agent: None,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn public_tracks_only() {
        let t = json!({"id":"QxamW","title":"Awake","user":{"name":"Tycho"},"duration":284,"is_streamable":true,"is_available":true,"access":{"stream":true},"is_stream_gated":false,"is_unlisted":false,"is_delete":false});
        let mut row = t.clone();
        row["artwork"] = json!({"480x480":"https://example.test/cover.jpg"});
        row["is_explicit"] = json!(true);
        let hit = search_song(&row).unwrap();
        assert_eq!(hit.id, "QxamW");
        assert_eq!(hit.duration_ms, 284_000);
        assert!(hit.artwork.is_some() && hit.explicit);
        let mut q = super::super::test_query();
        let tracks = [parse(&t).unwrap()];
        assert_eq!(
            public_match(ProviderId::Audius, &q, &tracks)
                .unwrap()
                .track_id,
            "QxamW"
        );
        q.excluded.push("QxamW".into());
        assert!(public_match(ProviderId::Audius, &q, &tracks).is_none());
        for (key, value) in [
            ("is_stream_gated", json!(true)),
            ("access", json!({"stream":false})),
            ("preview_cid", json!("clip")),
            ("title", json!("Awake (Preview)")),
            ("id", json!("../")),
            ("id", json!("")),
            ("id", json!("https://api.audius.co/v1/tracks/QxamW")),
            ("id", json!("QxamW?x=1")),
            ("id", json!("QxamW#frag")),
            ("id", json!("Qxam W")),
            ("id", json!("a".repeat(MAX_ID_LEN + 1))),
        ] {
            let mut row = t.clone();
            row[key] = value;
            assert!(parse(&row).is_none());
            assert!(search_song(&row).is_none());
        }
    }

    #[test]
    fn search_songs_deduplicates_caps_and_rejects_bad_artwork() {
        let make = |id: &str, art: &str| {
            json!({
                "id": id,
                "title": "Awake",
                "user": {"name": "Tycho"},
                "duration": 284,
                "artwork": {"480x480": art},
                "is_streamable": true,
                "is_available": true,
                "access": {"stream": true},
                "is_stream_gated": false,
                "is_unlisted": false,
                "is_delete": false
            })
        };
        let mut rows = vec![
            make("AbC1", "http://insecure.test/cover.jpg"),
            make("AbC1", "https://safe.test/dup.jpg"),
            make("AbC2", "https://safe.test/with space.jpg"),
            make("bad/id", "https://safe.test/cover.jpg"),
        ];
        for i in 0..30 {
            rows.push(make(&format!("Track{i}"), "https://safe.test/cover.jpg"));
        }
        let songs = collect_search_songs(&json!({"data": rows}));
        assert_eq!(songs.len(), 25);
        assert_eq!(songs[0].id, "AbC1");
        assert!(songs[0].artwork.is_none());
        assert_eq!(songs[1].id, "AbC2");
        assert!(songs[1].artwork.is_none());
        assert_eq!(songs[2].id, "Track0");
        assert_eq!(
            songs[2].artwork.as_deref(),
            Some("https://safe.test/cover.jpg")
        );
    }
}
