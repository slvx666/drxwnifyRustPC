//! Bandcamp public track search. Only accept uncapped streams from the track page.
use super::{SearchSong, preview_title, public_json, public_match};
use crate::matcher::Candidate;
use crate::provider::{
    AudioProvider, AudioQuery, AudioStream, ProviderError, ProviderId, ProviderMatch, ranked,
};
use drx_core::http::{Http, Method};
use regex::Regex;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::LazyLock;
use std::time::Duration;

const SEARCH: &str = "https://bandcamp.com/api/bcsearch_public_api/1/autocomplete_elastic";
const MAX_PAGE_LEN: usize = 512;
const MAX_SCAN: usize = 100;
const MAX_URL_LEN: usize = 2048;
static PAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^https://[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.bandcamp\.com/track/[a-zA-Z0-9_-]+$",
    )
    .unwrap()
});
static STREAM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^https://t[0-9]+\.bcbits\.com/stream/[a-zA-Z0-9_-]+/mp3-128/([0-9]+)(?:\?[^\s#]*)?$",
    )
    .unwrap()
});

fn valid_page_url(url: &str) -> bool {
    url.len() <= MAX_PAGE_LEN && !url.starts_with("https://www.bandcamp.com/") && PAGE.is_match(url)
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
    json["auto"]["results"]
        .as_array()
        .into_iter()
        .flatten()
        .take(MAX_SCAN)
        .filter_map(search_song)
        .filter(|song| seen.insert(song.id.clone()))
        .take(25)
        .collect()
}

pub struct Bandcamp(Http);
impl Bandcamp {
    pub fn new(http: Http) -> Self {
        Self(http)
    }
    async fn autocomplete(&self, text: &str) -> Result<Value, ProviderError> {
        let req = self
            .0
            .request(Method::POST, SEARCH)
            .json(&json!({"search_text":text,"search_filter":"t","full_page":true}));
        let json = public_json(&self.0, req, "Bandcamp").await?;
        if !json["auto"]["results"].is_array() {
            return Err(ProviderError("Bandcamp: missing search results".into()));
        }
        Ok(json)
    }

    /// The autocomplete response has no durations. Fetching every track page here
    /// would turn one lookup into dozens of requests. Check streamability on play.
    pub async fn search_songs(&self, text: &str) -> Result<Vec<SearchSong>, ProviderError> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(Vec::new());
        }
        let json = self.autocomplete(text).await?;
        Ok(collect_search_songs(&json))
    }

    pub async fn song(&self, id: &str) -> Result<Option<SearchSong>, ProviderError> {
        Ok(self.page(id).await?.map(|(track, _)| SearchSong {
            id: track.id,
            title: track.title,
            artist: track.artist,
            duration_ms: track.duration_s.unwrap_or_default() as u64 * 1000,
            artwork: None,
            explicit: false,
        }))
    }

    async fn page(&self, url: &str) -> Result<Option<(Candidate, String)>, ProviderError> {
        if !valid_page_url(url) {
            return Ok(None);
        }
        let req = self
            .0
            .request(Method::GET, url)
            .timeout(Duration::from_secs(4));
        let response = self
            .0
            .send(req)
            .await
            .map_err(|e| ProviderError(format!("Bandcamp: {e}")))?;
        if response.url().as_str() != url {
            return Ok(None);
        }
        let html = response
            .text()
            .await
            .map_err(|e| ProviderError(format!("Bandcamp: {e}")))?;
        parse_page(url, &html)
    }
}

fn result(row: &Value) -> Option<Candidate> {
    let id = row["item_url_path"].as_str()?;
    let title = row["name"].as_str()?.trim();
    let artist = row["band_name"].as_str()?.trim();
    if row["type"] != "t"
        || !valid_page_url(id)
        || preview_title(title)
        || title.is_empty()
        || artist.is_empty()
    {
        return None;
    }
    Some(Candidate {
        id: id.into(),
        title: title.into(),
        artist: artist.into(),
        duration_s: None,
        is_video: false,
    })
}

fn search_song(row: &Value) -> Option<SearchSong> {
    let c = result(row)?;
    Some(SearchSong {
        id: c.id,
        title: c.title,
        artist: c.artist,
        duration_ms: 0,
        artwork: row["img"]
            .as_str()
            .filter(|s| safe_https_url(s))
            .map(str::to_owned),
        explicit: row["is_explicit"] == true || row["explicit"] == true,
    })
}

fn parse_page(url: &str, html: &str) -> Result<Option<(Candidate, String)>, ProviderError> {
    let raw = html
        .split_once("data-tralbum=\"")
        .and_then(|(_, tail)| tail.split_once('"'))
        .map(|(data, _)| data)
        .ok_or_else(|| ProviderError("Bandcamp: missing player metadata".into()))?;
    let decoded = raw
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&");
    let data: Value = serde_json::from_str(&decoded)
        .map_err(|e| ProviderError(format!("Bandcamp: invalid player metadata: {e}")))?;
    Ok(playable(url, &data))
}

fn playable(url: &str, data: &Value) -> Option<(Candidate, String)> {
    let current = &data["current"];
    let id = current["id"].as_u64()?;
    let cap = &data["play_cap_data"];
    if current["type"] != "track"
        || current["streaming"] != 1
        || current["private"] == true
        || data["is_private_stream"] == true
        || (!cap.is_null() && cap["streaming_limits_enabled"] != false)
    {
        return None;
    }
    let t = data["trackinfo"]
        .as_array()?
        .iter()
        .find(|t| t["track_id"] == id)?;
    let title = t["title"].as_str()?.trim();
    let artist = t["artist"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| data["artist"].as_str())?
        .trim();
    let seconds = t["duration"].as_f64()?.round();
    if title.is_empty()
        || artist.is_empty()
        || preview_title(title)
        || !(1.0..=i32::MAX as f64).contains(&seconds)
        || t["streaming"] != 1
        // Unrestricted pages sometimes omit both the per-track and album limits.
        || !(t["is_capped"] == false || (cap.is_null() && t["is_capped"].is_null()))
        || t["private"] == true
        || t["is_draft"] == true
        || t["unreleased_track"] == true
        || t["is_preview"] == true
        || t["preview"] == true
    {
        return None;
    }
    let stream = t["file"]["mp3-128"].as_str()?;
    if STREAM
        .captures(stream)?
        .get(1)?
        .as_str()
        .parse::<u64>()
        .ok()?
        != id
    {
        return None;
    }
    Some((
        Candidate {
            id: url.into(),
            title: title.into(),
            artist: artist.into(),
            duration_s: Some(seconds as i64),
            is_video: false,
        },
        stream.into(),
    ))
}

#[async_trait::async_trait]
impl AudioProvider for Bandcamp {
    fn id(&self) -> ProviderId {
        ProviderId::Bandcamp
    }
    fn search_timeout(&self) -> Duration {
        Duration::from_secs(10)
    }
    async fn search(&self, q: &AudioQuery) -> Result<Option<ProviderMatch>, ProviderError> {
        let text = q.search_text();
        if text.trim().is_empty() {
            return Ok(None);
        }
        let json = self.autocomplete(text.trim()).await?;
        let tracks: Vec<_> = json["auto"]["results"]
            .as_array()
            .into_iter()
            .flatten()
            .take(MAX_SCAN)
            .filter_map(result)
            .collect();
        for hit in ranked(q, &tracks, 3, 3) {
            let Some((track, _)) = self.page(&hit.id).await? else {
                continue;
            };
            if let Some(m) = public_match(self.id(), q, &[track]) {
                return Ok(Some(m));
            }
        }
        Ok(None)
    }
    async fn stream(
        &self,
        q: &AudioQuery,
        m: &ProviderMatch,
    ) -> Result<Option<AudioStream>, ProviderError> {
        if m.provider != self.id() {
            return Ok(None);
        }
        let Some((track, url)) = self.page(&m.track_id).await? else {
            return Ok(None);
        };
        // A direct pick identifies this exact, validated page. Autocomplete can format
        // an artist credit differently from the track page. Keep fuzzy checks for matches.
        let direct = q
            .catalog_id
            .as_deref()
            .map(|id| id.strip_prefix("mfb:").unwrap_or(id))
            .and_then(|id| id.strip_prefix("src:BANDCAMP:"))
            == Some(m.track_id.as_str());
        Ok(
            (direct || public_match(self.id(), q, &[track]).is_some()).then_some(AudioStream {
                url,
                user_agent: None,
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const URL: &str = "https://tycho.bandcamp.com/track/awake";
    #[test]
    fn search_keeps_page_as_android_id_without_guessing_a_duration() {
        let mut row = json!({"type":"t","item_url_path":URL,"name":"Awake","band_name":"Tycho",
                             "img":"https://f4.bcbits.com/img/a.jpg", "is_explicit":true});
        let song = search_song(&row).unwrap();
        assert_eq!(song.id, URL);
        assert!(song.explicit);
        assert_eq!(song.duration_ms, 0);
        assert_eq!(
            song.artwork.as_deref(),
            Some("https://f4.bcbits.com/img/a.jpg")
        );
        row["item_url_path"] = json!("https://example.net/track/awake");
        assert!(search_song(&row).is_none());
        row["item_url_path"] = json!(URL);
        row["type"] = json!("a");
        assert!(search_song(&row).is_none());
    }

    #[test]
    fn valid_page_url_blocks_arbitrary_urls_and_collect_dedups() {
        assert!(valid_page_url(URL));
        assert!(valid_page_url("https://a.bandcamp.com/track/x_1-2"));
        let too_long = format!(
            "https://tycho.bandcamp.com/track/{}",
            "a".repeat(MAX_PAGE_LEN)
        );
        for bad in [
            "http://tycho.bandcamp.com/track/awake",
            "https://www.bandcamp.com/track/awake",
            "https://-bad.bandcamp.com/track/awake",
            "https://bad-.bandcamp.com/track/awake",
            "https://a.b.bandcamp.com/track/awake",
            "https://tycho.bandcamp.com:443/track/awake",
            "https://user@tycho.bandcamp.com/track/awake",
            "https://tycho.bandcamp.com/track/awake?from=search",
            "https://tycho.bandcamp.com/track/awake#part",
            "https://tycho.bandcamp.com/track/awake/extra",
            "https://tycho.bandcamp.com/album/awake",
            "https://tycho.bandcamp.com.evil.test/track/awake",
            too_long.as_str(),
        ] {
            assert!(!valid_page_url(bad), "should reject {bad}");
        }
        let make = |id: &str, img: &str| {
            json!({
                "type": "t",
                "item_url_path": id,
                "name": "Awake",
                "band_name": "Tycho",
                "img": img,
            })
        };
        let mut results = vec![
            make(URL, "http://insecure.test/a.jpg"),
            make(URL, "https://f4.bcbits.com/img/dup.jpg"),
            make(
                "https://tycho.bandcamp.com/track/other",
                "https://f4.bcbits.com/img/with space.jpg",
            ),
            make(
                "https://custom.example.com/track/awake",
                "https://f4.bcbits.com/img/a.jpg",
            ),
        ];
        for i in 0..30 {
            results.push(make(
                &format!("https://tycho.bandcamp.com/track/t-{i}"),
                "https://f4.bcbits.com/img/a.jpg",
            ));
        }
        let songs = collect_search_songs(&json!({"auto": {"results": results}}));
        assert_eq!(songs.len(), 25);
        assert_eq!(songs[0].id, URL);
        assert!(songs[0].artwork.is_none());
        assert_eq!(songs[0].duration_ms, 0);
        assert_eq!(songs[1].id, "https://tycho.bandcamp.com/track/other");
        assert!(songs[1].artwork.is_none());
        assert_eq!(songs[2].id, "https://tycho.bandcamp.com/track/t-0");
        assert_eq!(
            songs[2].artwork.as_deref(),
            Some("https://f4.bcbits.com/img/a.jpg")
        );
    }

    #[test]
    fn track_page_and_selection() {
        let q = super::super::test_query();
        let row = json!({"type":"t","item_url_path":URL,"name":"Awake","band_name":"Tycho"});
        assert_eq!(ranked(&q, &[result(&row).unwrap()], 3, 1)[0].id, URL);
        assert!(!PAGE.is_match("https://tycho.bandcamp.com.evil.test/track/awake"));
        let mut data = json!({"artist":"Tycho","current":{"type":"track","id":42,"streaming":1},
            "trackinfo":[{"track_id":41},{"track_id":42,"title":"Awake","duration":283.637,"streaming":1,"is_capped":false,
            "file":{"mp3-128":"https://t4.bcbits.com/stream/abc/mp3-128/42?a=1&b=2"}}]});
        let html = format!(
            "data-tralbum=\"{}\"",
            data.to_string()
                .replace('&', "&amp;")
                .replace('"', "&quot;")
        );
        let (mut track, url) = parse_page(URL, &html).unwrap().unwrap();
        assert!(url.ends_with("?a=1&b=2"));
        assert_eq!(
            public_match(ProviderId::Bandcamp, &q, &[track.clone()])
                .unwrap()
                .duration_ms,
            Some(284000)
        );
        track.duration_s = Some(30);
        assert!(public_match(ProviderId::Bandcamp, &q, &[track]).is_none());
        data["play_cap_data"] = json!({"streaming_limits_enabled":true});
        assert!(playable(URL, &data).is_none());
        data["trackinfo"][1]["is_capped"] = Value::Null;
        assert!(playable(URL, &data).is_none());
        data["play_cap_data"] = Value::Null;
        assert!(playable(URL, &data).is_some());
        data["trackinfo"][1]["is_capped"] = json!(true);
        assert!(playable(URL, &data).is_none());
        assert!(parse_page(URL, "<html></html>").is_err());
    }
}
