//! The search page (Android OnlineSearchScreen, LinkSearch.kt, the search history):
//!
//! - where to search: the main account's catalog, the library, or another linked account (SearchSource);
//! - every kind of result at once: tracks, artists, albums, playlists;
//! - a pasted Spotify / Yandex / YouTube / Drxwnify link opens what it names instead of a text search;
//! - suggestions while typing (YouTube Music's, as on Android) after the history's own matches;
//! - the history in the shared `search_history` table (the phone's 159 queries come with the backup);
//! - library search folds case and «ё»; explicit tracks are hidden when the phone's `hideExplicit` is on.

use crate::accounts::source_label;
use crate::playback::Playable;
use crate::{App, AppError, AppResult, ListSpec};
use drx_catalog::model::{
    AlbumSummary, ArtistRef, ArtistSummary, Image, Playlist, SearchResults, Source, Track,
};

/// Where a search looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchSource {
    All,
    /// The main account's catalog (Spotify's public catalog when no account is linked).
    Main,
    /// The listener's own library (database).
    Library,
    /// Another linked account's catalog.
    Catalog(Source),
    YouTubeMusic,
    SoundCloud,
    Bandcamp,
    Audius,
}

impl SearchSource {
    fn direct(self) -> bool {
        matches!(
            self,
            Self::YouTubeMusic | Self::SoundCloud | Self::Bandcamp | Self::Audius
        )
    }
}

fn direct_sources(order: Vec<(&str, &str, bool)>) -> Vec<(SearchSource, String)> {
    let mut sources = Vec::new();
    for (id, _, enabled) in order {
        let entry = match (id, enabled) {
            ("YOUTUBE", true) => (SearchSource::YouTubeMusic, "YT Music".into()),
            ("SOUNDCLOUD", true) => (SearchSource::SoundCloud, "SoundCloud".into()),
            ("BANDCAMP", true) => (SearchSource::Bandcamp, "Bandcamp".into()),
            ("AUDIUS", true) => (SearchSource::Audius, "Audius".into()),
            _ => continue,
        };
        if !sources.contains(&entry) {
            sources.push(entry);
        }
    }
    sources
}

fn is_valid_soundcloud_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 32 && id.bytes().all(|b| b.is_ascii_digit())
}

fn is_valid_audius_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn is_valid_bandcamp_id(id: &str) -> bool {
    if id.len() > 512 {
        return false;
    }
    let Some(rest) = id.strip_prefix("https://") else {
        return false;
    };
    let Some((host, slug)) = rest.split_once("/track/") else {
        return false;
    };
    let Some(sub) = host.strip_suffix(".bandcamp.com") else {
        return false;
    };
    let valid_sub = (1..=63).contains(&sub.len())
        && sub != "www"
        && !sub.starts_with('-')
        && !sub.ends_with('-')
        && sub
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    let valid_slug = !slug.is_empty()
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    valid_sub && valid_slug
}

fn safe_https_url(url: &str) -> bool {
    url.starts_with("https://")
        && url.len() <= 2048
        && !url
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
}

fn provider_track(prefix: &str, song: drx_resolver::providers::SearchSong) -> Track {
    Track {
        id: format!("src:{prefix}:{}", song.id),
        title: song.title,
        artists: vec![ArtistRef {
            id: String::new(),
            name: song.artist,
        }],
        duration_ms: song.duration_ms,
        explicit: song.explicit,
        album: song.artwork.filter(|url| safe_https_url(url)).map(|url| {
            drx_catalog::model::AlbumRef {
                id: String::new(),
                name: String::new(),
                images: vec![Image { url, width: None }],
            }
        }),
        isrc: None,
        plays: None,
    }
}

fn soundcloud_track(song: drx_resolver::providers::SearchSong) -> Track {
    provider_track("SOUNDCLOUD", song)
}

fn audius_track(song: drx_resolver::providers::SearchSong) -> Option<Track> {
    is_valid_audius_id(&song.id).then(|| provider_track("AUDIUS", song))
}

fn bandcamp_track(song: drx_resolver::providers::SearchSong) -> Option<Track> {
    is_valid_bandcamp_id(&song.id).then(|| provider_track("BANDCAMP", song))
}

/// A finished search: results, and tracks ready to play (VK tracks carry their URLs).
#[derive(Debug, Clone, Default)]
pub struct SearchOutcome {
    pub results: SearchResults,
    pub playable: Vec<Playable>,
    /// Ids are the library's (pages open from the database).
    pub library: bool,
    /// Local playlist ids in a mixed result.
    pub library_playlists: std::collections::HashSet<String>,
    /// At least one source failed or has not yet finished.
    pub partial: bool,
    /// The query was a link: the one thing it names.
    pub from_link: bool,
}

impl SearchOutcome {
    pub fn is_empty(&self) -> bool {
        let r = &self.results;
        r.tracks.is_empty() && r.artists.is_empty() && r.albums.is_empty() && r.playlists.is_empty()
    }

    fn filter(&mut self, hide: bool) {
        if hide {
            sync_outcome_tracks(self);
            self.playable.retain(|p| !p.track.explicit);
            self.results.tracks.retain(|t| !t.explicit);
        }
    }

    // Append only: a row already on screen keeps its playback index.
    fn append(&mut self, mut batch: Self) -> bool {
        let mut changed = sync_outcome_tracks(self);
        sync_outcome_tracks(&mut batch);

        if !batch.playable.is_empty() {
            let mut existing: Vec<TrackFold> = self
                .playable
                .iter()
                .map(|p| TrackFold::new(&p.track))
                .collect();
            for (p, t) in batch.playable.into_iter().zip(batch.results.tracks) {
                let mut incoming = TrackFold::new(&p.track);
                let mut meta_hit: Option<(usize, bool)> = None;
                let mut strong_hit = None;
                for (i, old) in existing.iter_mut().enumerate() {
                    if let Some(matched) =
                        strong_track_match(&self.playable[i].track, old.vk, &p.track, incoming.vk)
                    {
                        if matched {
                            strong_hit = Some(i);
                            break;
                        }
                        continue;
                    }
                    if !track_meta_eligible(
                        &self.playable[i].track,
                        old.official_explicit,
                        &p.track,
                        incoming.official_explicit,
                    ) {
                        continue;
                    }
                    let (ta, aa) = incoming.folded(&p.track);
                    if ta.is_empty() || aa.is_empty() {
                        continue;
                    }
                    let (oa, oaa) = old.folded(&self.playable[i].track);
                    if oa == ta && oaa == aa {
                        let same_explicit = self.playable[i].track.explicit == p.track.explicit;
                        if meta_hit.is_none_or(|(_, exact)| !exact && same_explicit) {
                            meta_hit = Some((i, same_explicit));
                        }
                    }
                }
                if let Some(i) = strong_hit.or_else(|| meta_hit.map(|(i, _)| i)) {
                    if !has_url(self.playable[i].url.as_deref()) && has_url(p.url.as_deref()) {
                        // A direct URL belongs to its provider's track, never attach it to another id.
                        self.results.tracks[i] = t;
                        self.playable[i] = p;
                        existing[i] = incoming;
                        changed = true;
                    }
                    continue;
                }
                self.results.tracks.push(t);
                self.playable.push(p);
                existing.push(incoming);
                changed = true;
            }
        }
        let r = &mut self.results;
        if !batch.results.artists.is_empty() {
            let mut artist_keys: Vec<String> = r.artists.iter().map(|b| fold(&b.name)).collect();
            for a in batch.results.artists {
                let name_key = fold(&a.name);
                let dup = r.artists.iter().zip(&artist_keys).any(|(b, b_key)| {
                    (!a.id.is_empty() && b.id == a.id)
                        || (!name_key.is_empty() && b_key == &name_key)
                });
                if !dup {
                    artist_keys.push(name_key);
                    r.artists.push(a);
                    changed = true;
                }
            }
        }
        if !batch.results.albums.is_empty() {
            let album_key = |a: &AlbumSummary| (fold(&a.name), fold_artists(&a.artists));
            let mut album_keys: Vec<(String, String)> = r.albums.iter().map(album_key).collect();
            for a in batch.results.albums {
                let key = album_key(&a);
                let dup = r.albums.iter().zip(&album_keys).any(|(b, b_key)| {
                    (!a.id.is_empty() && b.id == a.id)
                        || (!key.0.is_empty() && !key.1.is_empty() && b_key == &key)
                });
                if !dup {
                    album_keys.push(key);
                    r.albums.push(a);
                    changed = true;
                }
            }
        }
        for p in batch.results.playlists {
            if batch.library && !self.library_playlists.contains(&p.id) {
                self.library_playlists.insert(p.id.clone());
                changed = true;
            }
            if !r.playlists.iter().any(|b| b.id == p.id) {
                r.playlists.push(p);
                changed = true;
            }
        }
        changed
    }
}

fn canonical_id(id: &str) -> &str {
    id.strip_prefix("mfb:").unwrap_or(id)
}

fn parse_vk_id_part(s: &str) -> Option<i64> {
    let digits = s.strip_prefix('-').unwrap_or(s);
    if digits.is_empty() || digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<i64>().ok().filter(|&n| n != 0)
}

/// `src:VK:<owner>_<audio>[_<access_key>]` (with optional `mfb:` prefix) → `(owner, audio)`.
fn vk_track_key(id: &str) -> Option<(i64, i64)> {
    let rest = canonical_id(id).strip_prefix("src:VK:")?;
    let mut parts = rest.splitn(3, '_');
    let owner = parse_vk_id_part(parts.next()?)?;
    let audio = parse_vk_id_part(parts.next()?)?;
    Some((owner, audio))
}

/// Catalogs whose track ids reliably distinguish clean and explicit editions.
fn is_official_explicit_source(id: &str) -> bool {
    let id = canonical_id(id);
    if let Some(raw) = id.strip_prefix("ym_") {
        return !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit());
    }
    id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn clean_isrc(isrc: Option<&str>) -> Option<&str> {
    isrc.map(str::trim).filter(|s| !s.is_empty())
}

fn has_url(url: Option<&str>) -> bool {
    url.is_some_and(|u| !u.trim().is_empty())
}

fn playable_matches_tracks(playable: &[Playable], tracks: &[Track]) -> bool {
    playable.len() == tracks.len() && playable.iter().zip(tracks).all(|(p, t)| p.track == *t)
}

/// Keeps `results.tracks` and `playable` 1:1 without dropping tracks or losing stream URLs.
fn sync_outcome_tracks(outcome: &mut SearchOutcome) -> bool {
    if playable_matches_tracks(&outcome.playable, &outcome.results.tracks) {
        return false;
    }
    for track in outcome.results.tracks.drain(..) {
        if !outcome
            .playable
            .iter()
            .any(|p| same_track(&p.track, &track))
        {
            outcome.playable.push(Playable { track, url: None });
        }
    }
    outcome
        .results
        .tracks
        .extend(outcome.playable.iter().map(|p| p.track.clone()));
    true
}

struct TrackFold {
    vk: Option<(i64, i64)>,
    official_explicit: bool,
    folded: Option<(String, String)>,
}

impl TrackFold {
    fn new(track: &Track) -> Self {
        Self {
            vk: vk_track_key(&track.id),
            official_explicit: is_official_explicit_source(&track.id),
            folded: None,
        }
    }

    fn folded(&mut self, track: &Track) -> (&str, &str) {
        let (title, artists) = self
            .folded
            .get_or_insert_with(|| (fold(&track.title), fold_artists(&track.artists)));
        (title.as_str(), artists.as_str())
    }
}

fn strong_track_match(
    a: &Track,
    a_vk: Option<(i64, i64)>,
    b: &Track,
    b_vk: Option<(i64, i64)>,
) -> Option<bool> {
    let ca = canonical_id(&a.id);
    let cb = canonical_id(&b.id);
    if !ca.is_empty() && ca == cb {
        return Some(true);
    }
    if let (Some(x), Some(y)) = (a_vk, b_vk)
        && x == y
    {
        return Some(true);
    }
    if let (Some(x), Some(y)) = (clean_isrc(a.isrc.as_deref()), clean_isrc(b.isrc.as_deref())) {
        return Some(x.eq_ignore_ascii_case(y));
    }
    None
}

fn track_meta_eligible(a: &Track, a_official: bool, b: &Track, b_official: bool) -> bool {
    if a_official && b_official && a.explicit != b.explicit {
        return false;
    }
    a.duration_ms > 0 && b.duration_ms > 0 && a.duration_ms.abs_diff(b.duration_ms) <= 2000
}

fn same_track(a: &Track, b: &Track) -> bool {
    if let Some(matched) = strong_track_match(a, vk_track_key(&a.id), b, vk_track_key(&b.id)) {
        return matched;
    }
    if !track_meta_eligible(
        a,
        is_official_explicit_source(&a.id),
        b,
        is_official_explicit_source(&b.id),
    ) {
        return false;
    }
    let ta = fold(&a.title);
    let aa = fold_artists(&a.artists);
    !ta.is_empty() && !aa.is_empty() && ta == fold(&b.title) && aa == fold_artists(&b.artists)
}

fn has_cyrillic(s: &str) -> bool {
    s.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c))
}

fn is_query_noise(tok: &str) -> bool {
    matches!(
        tok,
        "feat" | "ft" | "featuring" | "the" | "and" | "of" | "a" | "an" | "и" | "в" | "на" | "с"
    )
}

fn edit_distance_at_most_one(a: &str, b: &str) -> bool {
    let mut ai = a.chars();
    let mut bi = b.chars();
    loop {
        match (ai.next(), bi.next()) {
            (None, None) => return true,
            (Some(_), None) => return ai.next().is_none(),
            (None, Some(_)) => return bi.next().is_none(),
            (Some(ac), Some(bc)) if ac == bc => continue,
            (Some(ac), Some(bc)) => {
                if ai.clone().eq(bi.clone()) {
                    return true;
                }
                let mut a_del = ai.clone();
                let mut b_ins = bi.clone();
                if a_del.next() == Some(bc) && a_del.eq(bi) {
                    return true;
                }
                return b_ins.next() == Some(ac) && ai.eq(b_ins);
            }
        }
    }
}

fn query_terms(q: &str) -> (Vec<&str>, bool) {
    let mut tokens = Vec::new();
    for tok in q.split_whitespace() {
        if !is_query_noise(tok) {
            tokens.push(tok);
        }
    }
    if tokens.is_empty() {
        tokens.extend(q.split_whitespace());
    }
    (tokens, has_cyrillic(q))
}

fn track_matches_terms(tokens: &[&str], q_cyr: bool, track: &Track) -> bool {
    if tokens.is_empty() {
        return true;
    }
    let mut hay = String::new();
    fold_into(&mut hay, &track.title);
    for a in &track.artists {
        fold_into(&mut hay, &a.name);
    }
    if let Some(album) = &track.album {
        fold_into(&mut hay, &album.name);
    }
    if hay.is_empty() {
        return false;
    }
    // Cross-script queries (e.g. Cyrillic query hitting Latin catalog metadata) cannot be matched literally.
    if q_cyr != has_cyrillic(&hay) {
        return true;
    }
    let hay_words: Vec<&str> = hay.split_whitespace().collect();
    tokens.iter().all(|tok| {
        let allow_fuzzy = tok.chars().count() >= 5;
        hay_words
            .iter()
            .any(|w| w.starts_with(tok) || (allow_fuzzy && edit_distance_at_most_one(tok, w)))
    })
}

fn catalog_has_suitable_tracks(query: &str, tracks: &[Track]) -> bool {
    if tracks.is_empty() {
        return false;
    }
    let q = fold(query);
    let (tokens, q_cyr) = query_terms(&q);
    tracks
        .iter()
        .any(|t| track_matches_terms(&tokens, q_cyr, t))
}

const SEARCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(12);
const VK_SECTION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);
const VK_SECTIONS_BUDGET: std::time::Duration = std::time::Duration::from_secs(8);

enum SearchEvent {
    Batch {
        src: SearchSource,
        batch: SearchOutcome,
        more: bool,
    },
    Done {
        incomplete: bool,
        err: Option<AppError>,
    },
}

#[derive(Clone, Copy)]
enum VkStep {
    Artists,
    Albums,
    Playlists,
}

fn vk_tracks_outcome(audios: Vec<drx_catalog::vk::VkAudio>) -> SearchOutcome {
    let tracks: Vec<Track> = audios.iter().map(|a| a.track.clone()).collect();
    let playable: Vec<Playable> = audios
        .into_iter()
        .map(|a| Playable {
            track: a.track,
            url: a.url,
        })
        .collect();
    SearchOutcome {
        results: SearchResults {
            tracks,
            ..Default::default()
        },
        playable,
        ..Default::default()
    }
}

async fn vk_section(
    vk: &drx_catalog::vk::Vk,
    q: &str,
    step: VkStep,
) -> Result<SearchOutcome, drx_catalog::vk::VkError> {
    let mut results = SearchResults::default();
    match step {
        VkStep::Artists => results.artists = vk.search_artists(q).await?,
        VkStep::Albums => results.albums = vk.search_albums(q).await?,
        VkStep::Playlists => results.playlists = vk.search_playlists(q).await?,
    }
    Ok(SearchOutcome {
        results,
        ..Default::default()
    })
}

async fn timed<T>(f: impl std::future::Future<Output = AppResult<T>>) -> AppResult<T> {
    tokio::time::timeout(SEARCH_TIMEOUT, f)
        .await
        .map_err(|_| AppError::Other("Время поиска истекло".into()))?
}

fn fold_into(out: &mut String, s: &str) {
    let mut need_space = !out.is_empty();
    for ch in s.chars().flat_map(char::to_lowercase) {
        let c = if ch == 'ё' { 'е' } else { ch };
        if c.is_alphanumeric() {
            if need_space && !out.is_empty() {
                out.push(' ');
            }
            out.push(c);
            need_space = false;
        } else if c.is_whitespace() {
            need_space = true;
        }
    }
}

fn fold_artists(artists: &[ArtistRef]) -> String {
    let mut out = String::new();
    for a in artists {
        fold_into(&mut out, &a.name);
    }
    out
}

/// Lower case, «ё» → «е», letters and digits only (Android normalizeForSearch).
pub fn fold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    fold_into(&mut out, s);
    out
}

fn url_in(text: &str) -> Option<String> {
    let t = text.trim();
    let start = t
        .find("https://")
        .or_else(|| t.find("http://"))
        .or_else(|| t.find("drxwnify://"))?;
    let rest = &t[start..];
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    Some(
        rest[..end]
            .trim_end_matches(['.', ',', ')', '»', '"'])
            .to_string(),
    )
}

#[derive(Debug, Clone, PartialEq)]
enum LinkTarget {
    Track(String),
    Album(String),
    Artist(String),
    Playlist(String),
    YouTube(String),
}

fn query_param(url: &str, key: &str) -> Option<String> {
    let q = url.split_once('?')?.1;
    q.split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v.split('#').next().unwrap_or(v).to_string())
}

fn is_video_id(s: &str) -> bool {
    s.len() == 11
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The site shared links point to (AppLinks.SITE): it answers a phone without the app with a page.
pub const LINK_SITE: &str = "https://drxwnify.pages.dev";

/// Uri.encode: everything but letters, digits and `_-.!~*'()` as %XX of its UTF-8 bytes.
fn uri_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"_-.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// What a share carries, as the phone's AppLinks.shareText: «Artist — Title» and
/// `https://drxwnify.pages.dev/<kind>/<id>?n=<title>&by=<artist>` (kind: track, album, playlist, artist).
pub fn share_text(kind: &str, id: &str, title: &str, by: &str) -> String {
    let (title, by) = (title.trim(), by.trim());
    let mut query = Vec::new();
    if !title.is_empty() {
        query.push(format!(
            "n={}",
            uri_encode(&title.chars().take(80).collect::<String>())
        ));
    }
    if !by.is_empty() {
        query.push(format!(
            "by={}",
            uri_encode(&by.chars().take(60).collect::<String>())
        ));
    }
    let link = format!(
        "{LINK_SITE}/{kind}/{}{}",
        uri_encode(id),
        if query.is_empty() {
            String::new()
        } else {
            format!("?{}", query.join("&"))
        }
    );
    let head = match (title.is_empty(), by.is_empty()) {
        (false, false) => format!("{by} — {title}\n"),
        (false, true) => format!("{title}\n"),
        _ => String::new(),
    };
    head + &link
}

/// A link that names a page of its own: ("album" | "artist", catalog id). Opened links go straight there, as the
/// phone does; anything else (a track, a playlist, a video) goes through the search.
pub fn link_page(text: &str) -> Option<(&'static str, String)> {
    match parse_link(&url_in(text)?)? {
        LinkTarget::Album(id) => Some(("album", id)),
        LinkTarget::Artist(id) => Some(("artist", id)),
        _ => None,
    }
}

/// What a link names (AppLinks.parse + LinkSearch.youTubeVideoId).
fn parse_link(url: &str) -> Option<LinkTarget> {
    let (scheme, rest) = url.split_once("://")?;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = host.to_lowercase();
    let host = host.trim_start_matches("www.").trim_start_matches("m.");
    let path = path.split(['?', '#']).next().unwrap_or("");
    let seg: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let numeric = |s: &&str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if host == "youtu.be" {
        return seg
            .first()
            .filter(|s| is_video_id(s))
            .map(|s| LinkTarget::YouTube(s.to_string()));
    }
    if host == "youtube.com" || host == "music.youtube.com" {
        let id = query_param(url, "v").or_else(|| {
            (seg.len() >= 2 && matches!(seg[0], "shorts" | "live" | "embed"))
                .then(|| seg[1].to_string())
        })?;
        return is_video_id(&id).then_some(LinkTarget::YouTube(id));
    }
    let (kind, id) = if scheme == "drxwnify" {
        (host.to_string(), seg.first()?.to_string())
    } else if host == "drxwnify.pages.dev" {
        (seg.first()?.to_string(), seg.get(1)?.to_string())
    } else if host == "open.spotify.com" {
        let s: Vec<&&str> = seg.iter().skip_while(|s| s.starts_with("intl-")).collect();
        (s.first()?.to_string(), s.get(1)?.to_string())
    } else if host
        .trim_start_matches("next.")
        .starts_with("music.yandex.")
    {
        let at = |i: usize| seg.get(i).copied();
        return match (at(0), at(1), at(2), at(3)) {
            (Some("album"), _, Some("track"), Some(t)) if numeric(&t) => {
                Some(LinkTarget::Track(format!("ym_{t}")))
            }
            (Some("track"), Some(t), _, _) if numeric(&t) => {
                Some(LinkTarget::Track(format!("ym_{t}")))
            }
            (Some("album"), Some(a), _, _) if numeric(&a) => {
                Some(LinkTarget::Album(format!("ym_{a}")))
            }
            (Some("artist"), Some(a), _, _) if numeric(&a) => {
                Some(LinkTarget::Artist(format!("ym_{a}")))
            }
            (Some("users"), Some(u), Some("playlists"), Some(k)) if numeric(&k) => {
                Some(LinkTarget::Playlist(format!("ym_{u}_{k}")))
            }
            _ => None,
        };
    } else {
        return None;
    };
    let id = id.replace("%3A", ":").replace("%3a", ":");
    let id = canonical_id(&id).to_owned();
    if let Some(v) = id.strip_prefix("yt:") {
        return is_video_id(v).then(|| LinkTarget::YouTube(v.to_string()));
    }
    match kind.as_str() {
        "track" => Some(LinkTarget::Track(id)),
        "album" => Some(LinkTarget::Album(id)),
        "artist" => Some(LinkTarget::Artist(id)),
        "playlist" => Some(LinkTarget::Playlist(id)),
        _ => None,
    }
}

impl App {
    /// Share the anonymous client-id lookup and stream cache with the player.
    pub(crate) fn sc(&self) -> std::sync::Arc<drx_resolver::providers::soundcloud::SoundCloud> {
        self.inner
            .sc
            .get_or_init(|| {
                std::sync::Arc::new(drx_resolver::providers::soundcloud::SoundCloud::new(
                    self.inner.http.clone(),
                ))
            })
            .clone()
    }

    pub fn search_sources(&self) -> Vec<(SearchSource, String)> {
        let main = self.main_account().unwrap_or(Source::Spotify);
        let mut out = vec![
            (SearchSource::All, "Везде".into()),
            (SearchSource::Main, source_label(main).into()),
            (SearchSource::Library, "Медиатека".into()),
        ];
        for s in [Source::Spotify, Source::Yandex, Source::Vk] {
            if s != main && (s == Source::Spotify || self.has_account(s)) {
                out.push((SearchSource::Catalog(s), source_label(s).into()));
            }
        }
        out.extend(direct_sources(self.source_order()));
        out
    }

    fn is_vk_source(&self, src: SearchSource) -> bool {
        src == SearchSource::Catalog(Source::Vk)
            || (src == SearchSource::Main && self.main_account() == Some(Source::Vk))
    }

    async fn search_vk_to_channel(
        &self,
        q: &str,
        src: SearchSource,
        tx: tokio::sync::mpsc::Sender<SearchEvent>,
    ) {
        let Some(vk) = self.vk() else {
            let _ = tx
                .send(SearchEvent::Done {
                    incomplete: false,
                    err: Some(AppError::Other("нет входа во ВКонтакте".into())),
                })
                .await;
            return;
        };
        let audios = match timed(async {
            vk.search(q, 40)
                .await
                .map_err(|e| AppError::Other(e.to_string()))
        })
        .await
        {
            Ok(a) => a,
            Err(e) => {
                let _ = tx
                    .send(SearchEvent::Done {
                        incomplete: false,
                        err: Some(e),
                    })
                    .await;
                return;
            }
        };
        let tracks_batch = vk_tracks_outcome(audios);
        if !tracks_batch.is_empty()
            && tx
                .send(SearchEvent::Batch {
                    src,
                    batch: tracks_batch,
                    more: true,
                })
                .await
                .is_err()
        {
            return;
        }
        let mut incomplete = false;
        let deadline = tokio::time::Instant::now() + VK_SECTIONS_BUDGET;
        for step in [VkStep::Artists, VkStep::Albums, VkStep::Playlists] {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                incomplete = true;
                break;
            }
            let limit = left.min(VK_SECTION_TIMEOUT);
            match tokio::time::timeout(limit, vk_section(&vk, q, step)).await {
                Ok(Ok(batch)) => {
                    if !batch.is_empty()
                        && tx
                            .send(SearchEvent::Batch {
                                src,
                                batch,
                                more: true,
                            })
                            .await
                            .is_err()
                    {
                        return;
                    }
                }
                Ok(Err(e)) => {
                    incomplete = true;
                    if e.stops_search() {
                        break;
                    }
                }
                Err(_) => {
                    incomplete = true;
                    break;
                }
            }
        }
        let _ = tx
            .send(SearchEvent::Done {
                incomplete,
                err: None,
            })
            .await;
    }

    pub async fn search_page(&self, query: &str, source: SearchSource) -> AppResult<SearchOutcome> {
        self.search_progressive(query, source, |_| {}).await
    }

    /// Intermediate snapshots are cumulative. Dropping this future aborts the JoinSet.
    pub async fn search_progressive(
        &self,
        query: &str,
        source: SearchSource,
        mut update: impl FnMut(&SearchOutcome),
    ) -> AppResult<SearchOutcome> {
        let q = query.trim();
        if q.is_empty() {
            return Ok(SearchOutcome::default());
        }
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(300),
            self.remember_search(q),
        )
        .await;
        let hide = self.hide_explicit();
        if let Some(url) = url_in(q) {
            let expanded = timed(async { Ok(self.expand_short_link(&url).await) }).await?;
            if let Some(target) = parse_link(&expanded) {
                let mut out = timed(self.open_link(target)).await?;
                if out.is_empty() {
                    return Err(AppError::Other("Не удалось открыть ссылку".into()));
                }
                out.filter(hide);
                self.remember(out.results.tracks.iter());
                return Ok(out);
            }
            if matches!(
                url.split("://").nth(1).and_then(|s| s.split('/').next()),
                Some("spotify.link" | "spotify.app.link")
            ) {
                return Err(AppError::Other("Не удалось раскрыть ссылку Spotify".into()));
            }
        }
        let is_all = source == SearchSource::All;
        if !is_all && !self.is_vk_source(source) {
            let mut out = timed(self.search_one(q, source)).await?;
            sync_outcome_tracks(&mut out);
            out.filter(hide);
            self.remember(out.results.tracks.iter());
            return Ok(out);
        }

        let sources = if is_all {
            self.search_sources()
        } else {
            vec![(source, String::new())]
        };
        let mut out = SearchOutcome::default();
        let mut failure = None;
        let mut incomplete = false;
        let mut catalog_hits = false;
        let has_reserve = is_all && sources.iter().any(|(src, _)| src.direct());
        for reserve in [false, true] {
            if reserve && (!is_all || catalog_hits || !has_reserve) {
                break;
            }
            let (tx, mut rx) = tokio::sync::mpsc::channel::<SearchEvent>(16);
            let mut jobs = tokio::task::JoinSet::new();
            let mut active = 0usize;
            for &(src, _) in &sources {
                if src == SearchSource::All || src.direct() != reserve {
                    continue;
                }
                let app = self.clone();
                let text = q.to_owned();
                let tx = tx.clone();
                active += 1;
                if app.is_vk_source(src) {
                    jobs.spawn(async move {
                        app.search_vk_to_channel(&text, src, tx).await;
                    });
                } else {
                    jobs.spawn(async move {
                        let (src_incomplete, err) = match timed(app.search_one(&text, src)).await {
                            Ok(batch) => {
                                let partial = batch.partial;
                                let _ = tx
                                    .send(SearchEvent::Batch {
                                        src,
                                        batch,
                                        more: false,
                                    })
                                    .await;
                                (partial, None)
                            }
                            Err(e) => (false, Some(e)),
                        };
                        let _ = tx
                            .send(SearchEvent::Done {
                                incomplete: src_incomplete,
                                err,
                            })
                            .await;
                    });
                }
            }
            drop(tx);
            while let Some(ev) = rx.recv().await {
                match ev {
                    SearchEvent::Batch {
                        src,
                        mut batch,
                        more,
                    } => {
                        if !more {
                            incomplete |= batch.partial;
                        }
                        sync_outcome_tracks(&mut batch);
                        batch.filter(hide);
                        if batch.is_empty() {
                            continue;
                        }
                        if matches!(src, SearchSource::Main | SearchSource::Catalog(_))
                            && catalog_has_suitable_tracks(q, &batch.results.tracks)
                        {
                            catalog_hits = true;
                        }
                        self.remember(batch.results.tracks.iter());
                        if out.append(batch)
                            && !out.is_empty()
                            && (more || active > 1 || (!reserve && !catalog_hits && has_reserve))
                        {
                            out.partial = true;
                            update(&out);
                        }
                    }
                    SearchEvent::Done {
                        incomplete: src_incomplete,
                        err,
                    } => {
                        active = active.saturating_sub(1);
                        incomplete |= src_incomplete;
                        if let Some(e) = err {
                            failure = Some(e);
                        }
                    }
                }
            }
            while let Some(joined) = jobs.join_next().await {
                if let Err(e) = joined {
                    incomplete = true;
                    if failure.is_none() {
                        failure = Some(AppError::Other(e.to_string()));
                    }
                }
            }
        }
        out.partial = failure.is_some() || incomplete;
        if out.is_empty()
            && let Some(e) = failure
        {
            return Err(e);
        }
        Ok(out)
    }

    async fn search_one(&self, q: &str, source: SearchSource) -> AppResult<SearchOutcome> {
        match source {
            SearchSource::Library => self.search_library(q).await,
            SearchSource::Main => {
                self.search_catalog(q, self.main_account().unwrap_or(Source::Spotify))
                    .await
            }
            SearchSource::Catalog(s) => self.search_catalog(q, s).await,
            SearchSource::YouTubeMusic
            | SearchSource::SoundCloud
            | SearchSource::Bandcamp
            | SearchSource::Audius => {
                if !direct_sources(self.source_order())
                    .iter()
                    .any(|(s, _)| *s == source)
                {
                    return Err(AppError::Other("Аудиоисточник выключен".into()));
                }
                let tracks: Vec<Track> = match source {
                    SearchSource::YouTubeMusic => self
                        .yt()
                        .search_songs(q)
                        .await
                        .map_err(|e| AppError::Other(e.0))?
                        .iter()
                        .filter(|item| is_video_id(&item.id))
                        .map(|item| crate::yt::track_of(item, None))
                        .collect(),
                    SearchSource::SoundCloud => self
                        .sc()
                        .search_songs(q)
                        .await
                        .map_err(|e| AppError::Other(e.0))?
                        .into_iter()
                        .filter(|song| is_valid_soundcloud_id(&song.id))
                        .map(soundcloud_track)
                        .collect(),
                    SearchSource::Bandcamp => {
                        drx_resolver::providers::bandcamp::Bandcamp::new(self.inner.http.clone())
                            .search_songs(q)
                            .await
                            .map_err(|e| AppError::Other(e.0))?
                            .into_iter()
                            .filter_map(bandcamp_track)
                            .collect()
                    }
                    SearchSource::Audius => {
                        drx_resolver::providers::audius::Audius::new(self.inner.http.clone())
                            .search_songs(q)
                            .await
                            .map_err(|e| AppError::Other(e.0))?
                            .into_iter()
                            .filter_map(audius_track)
                            .collect()
                    }
                    _ => unreachable!(),
                };
                Ok(SearchOutcome {
                    playable: plain(&tracks),
                    results: SearchResults {
                        tracks,
                        ..Default::default()
                    },
                    ..Default::default()
                })
            }
            SearchSource::All => unreachable!("aggregate search cannot be a child"),
        }
    }

    async fn search_catalog(&self, q: &str, s: Source) -> AppResult<SearchOutcome> {
        let err = |e: &dyn std::fmt::Display| AppError::Other(e.to_string());
        let (results, playable, partial) = match s {
            Source::Spotify => {
                let (r, is_partial) = self
                    .spotify_or_public()
                    .search_sections(q, 30)
                    .await
                    .map_err(|e| err(&e))?;
                let p = plain(&r.tracks);
                (r, p, is_partial)
            }
            Source::Yandex => {
                let y = self.yandex().unwrap_or_else(|| {
                    std::sync::Arc::new(drx_catalog::yandex::Yandex::new(
                        self.inner.http.clone(),
                        None,
                        None,
                    ))
                });
                let r = y.search_all(q).await.map_err(|e| err(&e))?;
                let p = plain(&r.tracks);
                (r, p, false)
            }
            Source::Vk => {
                let vk = self
                    .vk()
                    .ok_or_else(|| AppError::Other("нет входа во ВКонтакте".into()))?;
                let (r, audios) = vk.search_all(q).await.map_err(|e| err(&e))?;
                let p = audios
                    .into_iter()
                    .map(|a| Playable {
                        track: a.track,
                        url: a.url,
                    })
                    .collect();
                (r, p, false)
            }
        };
        Ok(SearchOutcome {
            results,
            playable,
            library: false,
            partial,
            from_link: false,
            ..Default::default()
        })
    }

    /// The library: songs (liked or in the library), artists, albums and playlists whose names match.
    async fn search_library(&self, q: &str) -> AppResult<SearchOutcome> {
        let needle = fold(q);
        if needle.is_empty() {
            return Ok(SearchOutcome {
                library: true,
                ..Default::default()
            });
        }
        // Store jobs outlive their caller. Stop scanning when a timeout or navigation drops it.
        let active = std::sync::Arc::new(());
        let caller = std::sync::Arc::downgrade(&active);
        let hide = self.hide_explicit();
        let covers = self.profile().covers_dir();
        let (songs, artists, albums, playlists) = self
            .store()
            .call(move |c| {
                let cancelled = || caller.strong_count() == 0;
                if cancelled() { return Ok(Default::default()); }
                let hit = |text: &str| !text.is_empty() && fold(text).contains(&needle);
                let mut songs = Vec::new();
                let heart = crate::lists::visible_heart(c);
                // Stream rows instead of materializing the whole library on each query.
                let mut st = c.prepare(&format!(
                    "SELECT s.id, s.title, (SELECT group_concat(name, ', ') FROM
                     (SELECT ar.name FROM song_artist_map m JOIN artist ar ON ar.id=m.artistId
                      WHERE m.songId=s.id ORDER BY m.position)), s.albumName, s.duration, {},
                     {heart}, (SELECT artistId FROM song_artist_map WHERE songId=s.id ORDER BY position LIMIT 1),
                     s.albumId, coalesce(s.explicit,0), s.isrc
                     FROM song s WHERE ({heart}=1 OR s.inLibrary IS NOT NULL)
                     AND (?1=0 OR coalesce(s.explicit,0)=0) ORDER BY {heart} DESC, s.totalPlayTime DESC",
                    crate::lists::SONG_COVER
                ))?;
                let mut rows = st.query([hide])?;
                while let Some(row) = rows.next()? {
                    if cancelled() { return Ok(Default::default()); }
                    let title: String = row.get(1)?;
                    let artists = row.get::<_,Option<String>>(2)?.unwrap_or_default();
                    let album: Option<String> = row.get(3)?;
                    if hit(&title) || hit(&artists) || album.as_deref().is_some_and(hit) {
                        let mut p = crate::playable_of(crate::lists::SongRow {
                            id: row.get(0)?, title, artists, album, duration_s: row.get(4)?,
                            thumbnail: row.get(5)?, liked: row.get(6)?, artist_id: row.get(7)?,
                            album_id: row.get(8)?, plays: None,
                        });
                        p.track.explicit = row.get(9)?;
                        p.track.isrc = row.get(10)?;
                        songs.push(p);
                        if songs.len() >= 50 { break; }
                    }
                }
                let mut artists = Vec::new();
                let mut st = c.prepare(&format!(
                    "SELECT a.id, a.name, a.thumbnailUrl FROM artist a WHERE a.bookmarkedAt IS NOT NULL
                     OR EXISTS (SELECT 1 FROM song_artist_map m JOIN song s ON s.id = m.songId
                                WHERE m.artistId = a.id AND ({heart} = 1 OR s.inLibrary IS NOT NULL))"
                ))?;
                let mut rows = st.query([])?;
                while let Some(row) = rows.next()? {
                    if cancelled() { return Ok(Default::default()); }
                    let name: String = row.get(1)?;
                    if hit(&name) {
                        let id: String = row.get(0)?;
                        let thumb: Option<String> = row.get(2)?;
                        artists.push(ArtistSummary {
                            id,
                            name,
                            images: thumb.map(|url| vec![Image { url, width: None }]).unwrap_or_default(),
                        });
                        if artists.len() >= 20 { break; }
                    }
                }
                let mut albums = Vec::new();
                let mut st = c.prepare(
                    "SELECT a.id, a.title, a.thumbnailUrl, a.year,
                     (SELECT group_concat(ar.name, ', ') FROM album_artist_map m JOIN artist ar ON ar.id = m.artistId WHERE m.albumId = a.id)
                     FROM album a",
                )?;
                let mut rows = st.query([])?;
                while let Some(row) = rows.next()? {
                    if cancelled() { return Ok(Default::default()); }
                    let name: String = row.get(1)?;
                    let by = row.get::<_, Option<String>>(4)?.unwrap_or_default();
                    if hit(&name) || hit(&by) {
                        let id: String = row.get(0)?;
                        let thumb: Option<String> = row.get(2)?;
                        let year: Option<i64> = row.get(3)?;
                        albums.push(AlbumSummary {
                            id,
                            name,
                            artists: vec![ArtistRef { id: String::new(), name: by }],
                            images: thumb.map(|url| vec![Image { url, width: None }]).unwrap_or_default(),
                            date: year.map(|y| y.to_string()),
                            kind: "album".into(),
                        });
                        if albums.len() >= 20 { break; }
                    }
                }
                let mut playlists = Vec::new();
                let mut st = c.prepare(&format!(
                    "SELECT p.id, p.name, p.thumbnailUrl, (SELECT count(*) FROM playlist_song_map m WHERE m.playlistId = p.id), {} FROM playlist p",
                    crate::PLAYLIST_FIRST_COVER
                ))?;
                let mut rows = st.query([])?;
                while let Some(row) = rows.next()? {
                    if cancelled() { return Ok(Default::default()); }
                    let name: String = row.get(1)?;
                    if hit(&name) {
                        let id: String = row.get(0)?;
                        let thumb = crate::playlist_cover(&covers, row.get(2)?, row.get(4)?);
                        let n: i64 = row.get(3)?;
                        playlists.push(Playlist {
                            id,
                            name,
                            description: None,
                            owner: None,
                            images: thumb.map(|url| vec![Image { url, width: None }]).unwrap_or_default(),
                            total: n.max(0) as u32,
                        });
                        if playlists.len() >= 20 { break; }
                    }
                }
                Ok((songs, artists, albums, playlists))
            })
            .await?;
        drop(active);
        let playable = songs;
        Ok(SearchOutcome {
            results: SearchResults {
                tracks: playable.iter().map(|p| p.track.clone()).collect(),
                artists,
                albums,
                playlists,
            },
            playable,
            library: true,
            from_link: false,
            ..Default::default()
        })
    }

    /// spotify.link/… → the open.spotify.com address it stands for (LinkSearch.expand).
    async fn expand_short_link(&self, url: &str) -> String {
        let host = url
            .split("://")
            .nth(1)
            .and_then(|r| r.split('/').next())
            .unwrap_or("");
        if !matches!(host, "spotify.link" | "spotify.app.link") {
            return url.to_string();
        }
        let Ok(resp) = self.inner.http.client().get(url).send().await else {
            return url.to_string();
        };
        let finalu = resp.url().to_string();
        if finalu.contains("open.spotify.com/") {
            return finalu;
        }
        // Some short links answer with a page carrying the address instead of a redirect.
        let body = resp.text().await.unwrap_or_default();
        body.find("https://open.spotify.com/")
            .map(|i| {
                body[i..]
                    .chars()
                    .take_while(|c| !matches!(c, '"' | '\'' | '<' | ' ' | '?'))
                    .collect()
            })
            .unwrap_or(finalu)
    }

    async fn open_link(&self, target: LinkTarget) -> AppResult<SearchOutcome> {
        let mut r = SearchResults::default();
        let mut playable = Vec::new();
        match target {
            LinkTarget::YouTube(id) => {
                if let Some(t) = self.youtube_track(&id).await {
                    playable.push(Playable {
                        track: t.clone(),
                        url: None,
                    });
                    r.tracks.push(t);
                }
            }
            LinkTarget::Track(id) if id.starts_with("src:VK:") => {
                let vk = self
                    .vk()
                    .ok_or_else(|| AppError::Other("Нет входа во ВКонтакте".into()))?;
                let audios = vk
                    .tracks_by_id(&[id["src:VK:".len()..].to_string()])
                    .await
                    .map_err(|e| AppError::Other(e.to_string()))?;
                if let Some(a) = audios.into_iter().next() {
                    r.tracks.push(a.track.clone());
                    playable.push(Playable {
                        track: a.track,
                        url: a.url,
                    });
                }
            }
            LinkTarget::Track(id) => {
                if let Some(t) = self.track_by_id(&id).await {
                    playable.push(Playable {
                        track: t.clone(),
                        url: None,
                    });
                    r.tracks.push(t);
                }
            }
            LinkTarget::Album(id) => {
                if let Some(a) = self.catalog_album_any(&id).await {
                    r.albums.push(AlbumSummary {
                        id: a.id,
                        name: a.name,
                        artists: a.artists,
                        images: a.images,
                        date: a.release_date,
                        kind: a.album_type.unwrap_or_else(|| "album".into()),
                    });
                }
            }
            LinkTarget::Artist(id) => {
                if let Some(p) = self.catalog_artist_any(&id).await {
                    r.artists.push(ArtistSummary {
                        id: p.id,
                        name: p.name,
                        images: p.images,
                    });
                }
            }
            LinkTarget::Playlist(id) => {
                let p = match Source::of_id(&id) {
                    Source::Yandex => self.yandex_any().playlist_info(&id).await.ok(),
                    Source::Spotify => self.spotify_or_public().playlist_info(&id).await.ok(),
                    Source::Vk => None,
                };
                r.playlists.extend(p);
            }
        }
        Ok(SearchOutcome {
            results: r,
            playable,
            library: false,
            from_link: true,
            ..Default::default()
        })
    }

    pub(crate) fn yandex_any(&self) -> std::sync::Arc<drx_catalog::yandex::Yandex> {
        self.yandex().unwrap_or_else(|| {
            std::sync::Arc::new(drx_catalog::yandex::Yandex::new(
                self.inner.http.clone(),
                None,
                None,
            ))
        })
    }

    async fn catalog_album_any(&self, id: &str) -> Option<drx_catalog::model::Album> {
        match Source::of_id(id) {
            Source::Yandex => self.yandex_any().album(id).await.ok(),
            Source::Spotify => self.spotify_or_public().album(id).await.ok(),
            Source::Vk => None,
        }
    }

    async fn catalog_artist_any(&self, id: &str) -> Option<drx_catalog::model::ArtistPage> {
        match Source::of_id(id) {
            Source::Yandex => self.yandex_any().artist(id).await.ok(),
            Source::Spotify => self.spotify_or_public().artist(id).await.ok(),
            Source::Vk => self.vk()?.artist(id).await.ok().map(|(p, _)| p),
        }
    }

    /// A track by catalog id: Yandex directly; Spotify via its embed page (the track lookup is refused for
    /// everyone), then the search under the same id for the album (LinkSearch.track).
    async fn track_by_id(&self, id: &str) -> Option<Track> {
        if Source::of_id(id) == Source::Yandex {
            return self
                .yandex_any()
                .tracks(&[id.trim_start_matches("ym_").to_string()])
                .await
                .ok()?
                .into_iter()
                .next();
        }
        let html = self
            .inner
            .http
            .client()
            .get(format!("https://open.spotify.com/embed/track/{id}"))
            .header("User-Agent", "Mozilla/5.0")
            .send()
            .await
            .ok()?
            .text()
            .await
            .ok()?;
        let start = html.find("<script id=\"__NEXT_DATA__\" type=\"application/json\">")?;
        let json = &html[start..];
        let json = &json[json.find('>')? + 1..];
        let json = &json[..json.find("</script>")?];
        let v: serde_json::Value = serde_json::from_str(json).ok()?;
        let e = v.pointer("/props/pageProps/state/data/entity")?;
        let name = e.get("name")?.as_str()?.to_string();
        let artists: Vec<ArtistRef> = e
            .get("artists")
            .and_then(|a| a.as_array())
            .map(|a| {
                a.iter()
                    .map(|o| ArtistRef {
                        id: o
                            .get("uri")
                            .and_then(|u| u.as_str())
                            .and_then(|u| u.rsplit(':').next())
                            .unwrap_or("")
                            .to_string(),
                        name: o
                            .get("name")
                            .and_then(|n| n.as_str())
                            .unwrap_or("")
                            .to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let query = format!(
            "{} {name}",
            artists.first().map(|a| a.name.as_str()).unwrap_or("")
        );
        if let Ok(found) = self
            .spotify_or_public()
            .search_tracks(query.trim(), 20)
            .await
            && let Some(t) = found.into_iter().find(|t| t.id == id)
        {
            return Some(t);
        }
        let images: Vec<Image> = e
            .pointer("/visualIdentity/image")
            .and_then(|a| a.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|o| {
                        Some(Image {
                            url: o.get("url")?.as_str()?.to_string(),
                            width: o.get("maxWidth").and_then(|w| w.as_u64()).map(|w| w as u32),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Some(Track {
            id: id.to_string(),
            title: name,
            artists,
            album: Some(drx_catalog::model::AlbumRef {
                id: String::new(),
                name: String::new(),
                images,
            }),
            duration_ms: e.get("duration").and_then(|d| d.as_u64()).unwrap_or(0),
            isrc: None,
            plays: None,
            explicit: e
                .get("isExplicit")
                .and_then(|x| x.as_bool())
                .unwrap_or(false),
        })
    }

    /// A YouTube video as a track (its id plays directly: the resolver takes video ids as they are).
    async fn youtube_track(&self, id: &str) -> Option<Track> {
        let yt = self.yt();
        let (title, author, secs, thumb) = yt.video_info(id).await?;
        Some(Track {
            id: id.to_string(),
            title,
            artists: vec![ArtistRef {
                id: String::new(),
                name: author,
            }],
            album: thumb.map(|url| drx_catalog::model::AlbumRef {
                id: String::new(),
                name: String::new(),
                images: vec![Image { url, width: None }],
            }),
            duration_ms: secs * 1000,
            isrc: None,
            plays: None,
            explicit: false,
        })
    }

    /// Suggestions while typing: matching history first (up to 3), then YouTube Music's (Android's source).
    pub async fn search_suggestions(&self, query: &str) -> (Vec<String>, Vec<String>) {
        let history = self.search_history(query, 3).await;
        if query.trim().is_empty() || url_in(query).is_some() {
            return (self.search_history("", 12).await, Vec::new());
        }
        let yt = self.yt();
        let online: Vec<String> = yt
            .suggestions(query.trim())
            .await
            .into_iter()
            .filter(|s| !history.iter().any(|h| h.eq_ignore_ascii_case(s)))
            .take(8)
            .collect();
        (history, online)
    }

    /// The history, newest first, filtered by `prefix` (contains, folded).
    pub async fn search_history(&self, prefix: &str, limit: usize) -> Vec<String> {
        let needle = fold(prefix);
        self.store()
            .call(move |c| {
                let mut st =
                    c.prepare("SELECT query FROM search_history ORDER BY id DESC LIMIT 500")?;
                let mut out: Vec<String> = Vec::new();
                for q in st.query_map([], |r| r.get::<_, String>(0))? {
                    let q = q?;
                    if (needle.is_empty() || fold(&q).contains(&needle))
                        && !out.iter().any(|x| x == &q)
                    {
                        out.push(q);
                        if out.len() >= limit {
                            break;
                        }
                    }
                }
                Ok(out)
            })
            .await
            .unwrap_or_default()
    }

    /// Adds a query to the history (a repeat moves to the top).
    pub async fn remember_search(&self, query: &str) -> AppResult<()> {
        // «Пауза истории поиска» (pauseSearchHistory).
        if self.pref_bool("pauseSearchHistory").unwrap_or(false) {
            return Ok(());
        }
        let q = query.trim().to_string();
        self.store()
            .call(move |c| {
                c.execute("DELETE FROM search_history WHERE query = ?1", [&q])?;
                c.execute("INSERT INTO search_history (query) VALUES (?1)", [&q])?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn forget_search(&self, query: &str) -> AppResult<()> {
        let q = query.to_string();
        self.store()
            .call(move |c| {
                c.execute("DELETE FROM search_history WHERE query = ?1", [&q])?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn clear_search_history(&self) -> AppResult<()> {
        self.store()
            .call(|c| {
                c.execute("DELETE FROM search_history", [])?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// Plays search results (VK ones with their URLs) from `index`.
    pub fn play_found(&self, tracks: Vec<Playable>, index: usize) {
        self.remember(tracks.iter().map(|p| &p.track));
        self.inner.playback.play_list(tracks, index);
    }

    /// The page a playlist result opens.
    pub fn playlist_page(&self, id: &str, library: bool) -> ListSpec {
        if library {
            return ListSpec::Playlist { id: id.to_string() };
        }
        match Source::of_id(id) {
            Source::Yandex => ListSpec::YandexPlaylist { id: id.to_string() },
            Source::Vk => ListSpec::VkPlaylist { id: id.to_string() },
            Source::Spotify => ListSpec::SpotifyPlaylist { id: id.to_string() },
        }
    }
}

fn plain(tracks: &[Track]) -> Vec<Playable> {
    tracks
        .iter()
        .map(|t| Playable {
            track: t.clone(),
            url: None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_sources_respect_switches_and_deduplicate_order() {
        let sources = direct_sources(vec![
            ("YOUTUBE", "", false),
            ("SOUNDCLOUD", "", true),
            ("BANDCAMP", "", true),
            ("AUDIUS", "", false),
            ("SOUNDCLOUD", "", true),
            ("BANDCAMP", "", true),
            ("AUDIUS", "", true),
            ("VK", "", true),
        ]);
        assert_eq!(
            sources,
            vec![
                (SearchSource::SoundCloud, "SoundCloud".into()),
                (SearchSource::Bandcamp, "Bandcamp".into()),
                (SearchSource::Audius, "Audius".into()),
            ]
        );
    }

    #[test]
    fn direct_track_ids_reject_arbitrary_urls_and_sanitize_artwork() {
        let audius = audius_track(drx_resolver::providers::SearchSong {
            id: "QxamW".into(),
            title: "Awake".into(),
            artist: "Tycho".into(),
            artwork: Some("http://insecure.test/cover.jpg".into()),
            duration_ms: 284_000,
            explicit: false,
        })
        .unwrap();
        assert_eq!(audius.id, "src:AUDIUS:QxamW");
        assert!(audius.album.is_none());

        for bad in [
            "",
            "../x",
            "https://api.audius.co/v1/tracks/QxamW",
            "QxamW?a=1",
            "QxamW#x",
        ] {
            assert!(
                audius_track(drx_resolver::providers::SearchSong {
                    id: bad.into(),
                    title: "T".into(),
                    artist: "A".into(),
                    artwork: None,
                    duration_ms: 1000,
                    explicit: false,
                })
                .is_none()
            );
        }

        let bc_url = "https://tycho.bandcamp.com/track/awake";
        let bc = bandcamp_track(drx_resolver::providers::SearchSong {
            id: bc_url.into(),
            title: "Awake".into(),
            artist: "Tycho".into(),
            artwork: Some("https://f4.bcbits.com/img/a.jpg".into()),
            duration_ms: 0,
            explicit: false,
        })
        .unwrap();
        assert_eq!(bc.id, format!("src:BANDCAMP:{bc_url}"));
        assert!(bc.album.is_some());

        for bad in [
            "http://tycho.bandcamp.com/track/awake",
            "https://www.bandcamp.com/track/awake",
            "https://tycho.bandcamp.com.evil.test/track/awake",
            "https://tycho.bandcamp.com/track/awake?x=1",
            "https://tycho.bandcamp.com/track/awake#x",
            "https://tycho.bandcamp.com/album/awake",
            "https://-bad.bandcamp.com/track/awake",
        ] {
            assert!(
                bandcamp_track(drx_resolver::providers::SearchSong {
                    id: bad.into(),
                    title: "T".into(),
                    artist: "A".into(),
                    artwork: None,
                    duration_ms: 0,
                    explicit: false,
                })
                .is_none()
            );
        }
    }

    #[test]
    fn suitable_catalog_tracks_gate_direct_fallback() {
        let mk = |title: &str, artist: &str| Track {
            id: "t".into(),
            title: title.into(),
            artists: vec![ArtistRef {
                id: String::new(),
                name: artist.into(),
            }],
            duration_ms: 200_000,
            explicit: false,
            album: None,
            isrc: None,
            plays: None,
        };
        assert!(catalog_has_suitable_tracks(
            "Tycho Awake",
            &[mk("Awake", "Tycho")]
        ));
        assert!(!catalog_has_suitable_tracks(
            "Tycho UnreleasedDemo",
            &[mk("Awake", "Tycho")]
        ));
        assert!(!catalog_has_suitable_tracks("Tycho Awake", &[]));
        assert!(catalog_has_suitable_tracks(
            "Radiohead Creap",
            &[mk("Creep", "Radiohead")]
        ));
        assert!(catalog_has_suitable_tracks(
            "Линкин Парк",
            &[mk("Numb", "Linkin Park")]
        ));
        assert!(catalog_has_suitable_tracks(
            "Artist Track feat. Guest",
            &[mk("Track", "Artist, Guest")]
        ));
        assert!(catalog_has_suitable_tracks(
            "Linkin Par",
            &[mk("Numb", "Linkin Park")]
        ));
        assert!(!catalog_has_suitable_tracks(
            "Tycho live",
            &[mk("Alive", "Tycho")]
        ));
        assert!(!catalog_has_suitable_tracks(
            "Tycho Awake live",
            &[mk("Awake", "Tycho")]
        ));
        assert!(!catalog_has_suitable_tracks(
            "Artist mix",
            &[mk("Song (Remix)", "Artist")]
        ));
        assert!(!catalog_has_suitable_tracks(
            "Artist ost",
            &[mk("Ghost", "Artist")]
        ));
        assert!(!catalog_has_suitable_tracks(
            "Artist cover",
            &[mk("Discover", "Artist")]
        ));
        assert!(edit_distance_at_most_one("creep", "creep"));
        assert!(edit_distance_at_most_one("creap", "creep"));
        assert!(edit_distance_at_most_one("crep", "creep"));
        assert!(edit_distance_at_most_one("creeps", "creep"));
        assert!(!edit_distance_at_most_one("crepe", "creep"));
        assert!(!edit_distance_at_most_one("creep", "crxepx"));
    }

    #[test]
    fn direct_tracks_keep_provider_ids_after_filtering() {
        let sc = soundcloud_track(drx_resolver::providers::SearchSong {
            id: "123".into(),
            title: "SC".into(),
            artist: "A".into(),
            artwork: None,
            duration_ms: 42000,
            explicit: false,
        });
        let mut out = batch("abcdefghijk", "YT", true, None);
        out.playable.extend(plain(std::slice::from_ref(&sc)));
        out.results.tracks.push(sc);
        out.filter(true);
        assert_eq!(out.results.tracks[0].id, "src:SOUNDCLOUD:123");
        assert_eq!(out.playable[0].track.id, out.results.tracks[0].id);
    }

    fn batch(id: &str, title: &str, explicit: bool, url: Option<&str>) -> SearchOutcome {
        let track = Track {
            id: id.into(),
            title: title.into(),
            artists: vec![ArtistRef {
                id: "artist".into(),
                name: "Artist".into(),
            }],
            duration_ms: 120000,
            explicit,
            album: None,
            isrc: None,
            plays: None,
        };
        let mut out = SearchOutcome::default();
        out.results.tracks.push(track.clone());
        out.playable.push(Playable {
            track,
            url: url.map(String::from),
        });
        out
    }

    #[test]
    fn merged_queue_keeps_indices_urls_and_filters_explicit() {
        let mut out = SearchOutcome::default();
        out.append(batch("mfb:src:VK:1_2", "First", false, None));
        out.append(batch("second", "Second", false, None));
        out.append(batch("src:VK:1_2", "First", false, Some("stream")));
        out.append(batch("ym_123", "SECOND", false, None));
        let mut hidden = batch("hidden", "Hidden", true, Some("hidden"));
        hidden.from_link = true;
        hidden.filter(true);
        assert!(hidden.is_empty() && hidden.playable.is_empty());
        out.append(hidden);
        assert_eq!(out.playable.len(), 2);
        assert_eq!(out.results.tracks[0].id, "src:VK:1_2");
        assert_eq!(out.playable[0].url.as_deref(), Some("stream"));
        assert_eq!(out.results.tracks[1].id, "second");
        assert!(
            out.results
                .tracks
                .iter()
                .eq(out.playable.iter().map(|p| &p.track))
        );
    }

    #[test]
    fn mixed_playlists_keep_library_origin_by_id() {
        let mut out = SearchOutcome::default();
        for (id, library) in [("online", false), ("local", true), ("local", false)] {
            let mut page = SearchOutcome {
                library,
                ..Default::default()
            };
            page.results.playlists.push(Playlist {
                id: id.into(),
                name: "Same name".into(),
                owner: None,
                description: None,
                images: vec![],
                total: 0,
            });
            out.append(page);
        }
        assert_eq!(out.results.playlists.len(), 2);
        assert!(out.library_playlists.contains("local"));
        assert!(!out.library_playlists.contains("online"));
    }

    #[test]
    fn shared_vk_track_keeps_case_and_access_key() {
        let link = share_text("track", "mfb:src:VK:-1_2_AbC", "", "");
        assert_eq!(
            parse_link(&link),
            Some(LinkTarget::Track("src:VK:-1_2_AbC".into()))
        );
    }

    #[test]
    fn vk_access_key_rotation_deduplicates_and_upgrades_url() {
        assert_eq!(vk_track_key("mfb:src:VK:-100_42_old"), Some((-100, 42)));
        assert_eq!(vk_track_key("src:VK:-100_42"), Some((-100, 42)));
        assert_eq!(vk_track_key("src:VK:0_1"), None);
        assert_eq!(vk_track_key("src:VK:1_0"), None);
        assert_eq!(vk_track_key("src:VK:01_2"), None);
        assert_eq!(vk_track_key("src:VK:+1_2"), None);
        assert_eq!(vk_track_key("src:VK:abc_1"), None);

        let mut old = batch("mfb:src:VK:-100_42_oldKey", "Song", false, None);
        old.results.tracks[0].duration_ms = 0;
        old.playable[0].track.duration_ms = 0;
        old.playable[0].track.title = "Song (Old)".into();
        old.results.tracks[0].title = "Song (Old)".into();

        let blank_url = batch("src:VK:-100_42_midKey", "Song", false, Some("   "));
        let fresh = batch(
            "src:VK:-100_42_newKey",
            "Song (Remaster)",
            false,
            Some("https://vk.test/stream.m3u8"),
        );
        let other = batch("src:VK:-100_43_key", "Another", false, None);

        let mut out = SearchOutcome::default();
        assert!(out.append(old));
        assert!(!out.append(blank_url));
        assert!(out.append(fresh));
        assert!(out.append(other));

        assert_eq!(out.playable.len(), 2);
        assert_eq!(out.results.tracks[0].id, "src:VK:-100_42_newKey");
        assert_eq!(
            out.playable[0].url.as_deref(),
            Some("https://vk.test/stream.m3u8")
        );
        assert_eq!(out.results.tracks[1].id, "src:VK:-100_43_key");
        assert!(
            out.results
                .tracks
                .iter()
                .eq(out.playable.iter().map(|p| &p.track))
        );
    }

    #[test]
    fn same_track_preserves_versions_and_avoids_empty_collisions() {
        let mk = |id: &str,
                  title: &str,
                  artist: &str,
                  duration_ms: u64,
                  explicit: bool,
                  isrc: Option<&str>| Track {
            id: id.into(),
            title: title.into(),
            artists: vec![ArtistRef {
                id: String::new(),
                name: artist.into(),
            }],
            duration_ms,
            explicit,
            album: None,
            isrc: isrc.map(String::from),
            plays: None,
        };
        let sp_explicit = mk(
            "4cOdK2wGLETKBW3PvgPWqT",
            "Song",
            "Artist",
            200_000,
            true,
            None,
        );
        let sp_clean = mk(
            "4cOdK2wGLETKBW3PvgPWqU",
            "Song",
            "Artist",
            200_000,
            false,
            None,
        );
        let ym_clean = mk("ym_12345", "Song", "Artist", 200_000, false, None);
        assert!(!same_track(&sp_explicit, &sp_clean));
        assert!(!same_track(&sp_explicit, &ym_clean));
        assert!(same_track(&sp_clean, &ym_clean));

        // VK uploads may omit `is_explicit`, so they still deduplicate against catalog entries.
        let vk_missing_flag = mk("src:VK:1_2_k", "Song", "Artist", 200_000, false, None);
        assert!(same_track(&sp_explicit, &vk_missing_flag));

        // Prefer matching explicitness when attaching a VK URL alongside clean and explicit editions.
        let mut out = SearchOutcome::default();
        for t in [sp_explicit.clone(), sp_clean.clone()] {
            out.results.tracks.push(t.clone());
            out.playable.push(Playable {
                track: t,
                url: None,
            });
        }
        let mut vk_batch = SearchOutcome::default();
        vk_batch.results.tracks.push(vk_missing_flag.clone());
        vk_batch.playable.push(Playable {
            track: vk_missing_flag,
            url: Some("https://vk.test/clean.mp3".into()),
        });
        assert!(out.append(vk_batch));
        assert_eq!(out.results.tracks.len(), 2);
        assert_eq!(out.results.tracks[0].id, sp_explicit.id);
        assert_eq!(out.results.tracks[1].id, "src:VK:1_2_k");
        assert_eq!(
            out.playable[1].url.as_deref(),
            Some("https://vk.test/clean.mp3")
        );

        // Prefer a strong VK key match over an earlier metadata match.
        let mut out = SearchOutcome::default();
        let stale_vk = mk("src:VK:7_8_old", "Song", "Artist", 200_000, false, None);
        for t in [sp_clean.clone(), stale_vk] {
            out.results.tracks.push(t.clone());
            out.playable.push(Playable {
                track: t,
                url: None,
            });
        }
        let fresh_vk = mk("src:VK:7_8_new", "Song", "Artist", 200_000, false, None);
        let mut vk_batch = SearchOutcome::default();
        vk_batch.results.tracks.push(fresh_vk.clone());
        vk_batch.playable.push(Playable {
            track: fresh_vk,
            url: Some("https://vk.test/7_8.mp3".into()),
        });
        assert!(out.append(vk_batch));
        assert_eq!(out.results.tracks[0].id, sp_clean.id);
        assert_eq!(out.results.tracks[1].id, "src:VK:7_8_new");
        assert_eq!(
            out.playable[1].url.as_deref(),
            Some("https://vk.test/7_8.mp3")
        );

        // Unknown durations, blank/punctuation titles or artists, blank ISRCs, and empty IDs stay distinct.
        let bc1 = mk(
            "src:BANDCAMP:https://a.bandcamp.com/track/one",
            "Untitled",
            "Band",
            0,
            false,
            None,
        );
        let bc2 = mk(
            "src:BANDCAMP:https://a.bandcamp.com/track/two",
            "Untitled",
            "Band",
            0,
            false,
            None,
        );
        assert!(!same_track(&bc1, &bc2));
        assert!(!same_track(
            &mk("a", "???", "Artist", 120_000, false, Some("   ")),
            &mk("b", "!!!", "Artist", 120_000, false, Some("   ")),
        ));
        assert!(!same_track(
            &mk("a", "Intro", "", 120_000, false, None),
            &mk("b", "Intro", "", 120_000, false, None),
        ));
        assert!(!same_track(
            &mk("", "First", "Artist", 120_000, false, None),
            &mk("", "Second", "Artist", 120_000, false, None),
        ));
        assert!(!same_track(
            &mk("a", "Song", "Artist", 120_000, false, Some("USAAA1111111")),
            &mk("b", "Song", "Artist", 120_000, false, Some("USBBB2222222")),
        ));
        assert!(same_track(
            &mk("a", "Song", "Artist", 120_000, false, Some("usaaa1111111")),
            &mk(
                "b",
                "Different Title",
                "Other",
                180_000,
                true,
                Some("USAAA1111111")
            ),
        ));
    }

    #[test]
    fn append_and_filter_realign_tracks_and_playable() {
        let first = batch("first", "First", false, Some("https://vk.test/1.mp3"));
        let second = batch("second", "Second", false, None);
        let explicit = batch("exp", "Explicit", true, None);

        // `self.results.tracks` lagging behind `self.playable` must not panic or lose the URL.
        let mut out = SearchOutcome {
            playable: first.playable.clone(),
            ..Default::default()
        };
        let mut incoming = SearchOutcome::default();
        incoming
            .results
            .tracks
            .push(first.results.tracks[0].clone());
        incoming
            .results
            .tracks
            .push(second.results.tracks[0].clone());
        incoming.playable.push(Playable {
            track: first.results.tracks[0].clone(),
            url: None,
        });
        assert!(out.append(incoming));
        assert_eq!(out.playable.len(), 2);
        assert_eq!(
            out.playable[0].url.as_deref(),
            Some("https://vk.test/1.mp3")
        );
        assert_eq!(out.results.tracks[1].id, "second");
        assert!(
            out.results
                .tracks
                .iter()
                .eq(out.playable.iter().map(|p| &p.track))
        );

        // `filter(true)` aligns before removing explicit entries.
        let mut misaligned = SearchOutcome {
            results: SearchResults {
                tracks: vec![first.results.tracks[0].clone()],
                ..Default::default()
            },
            playable: vec![explicit.playable[0].clone(), second.playable[0].clone()],
            ..Default::default()
        };
        misaligned.filter(true);
        assert_eq!(misaligned.results.tracks.len(), 2);
        assert_eq!(misaligned.results.tracks[0].id, "second");
        assert_eq!(misaligned.results.tracks[1].id, "first");
        assert!(
            misaligned
                .results
                .tracks
                .iter()
                .eq(misaligned.playable.iter().map(|p| &p.track))
        );

        // Albums with missing artists or artists with punctuation-only names are not collapsed.
        let mut meta = SearchOutcome::default();
        let mut page = SearchOutcome::default();
        page.results.artists.push(ArtistSummary {
            id: "a1".into(),
            name: "???".into(),
            images: vec![],
        });
        page.results.artists.push(ArtistSummary {
            id: "a2".into(),
            name: "!!!".into(),
            images: vec![],
        });
        page.results.albums.push(AlbumSummary {
            id: "al1".into(),
            name: "Greatest Hits".into(),
            artists: vec![],
            images: vec![],
            date: None,
            kind: "album".into(),
        });
        page.results.albums.push(AlbumSummary {
            id: "al2".into(),
            name: "Greatest Hits".into(),
            artists: vec![],
            images: vec![],
            date: None,
            kind: "album".into(),
        });
        assert!(meta.append(page));
        assert_eq!(meta.results.artists.len(), 2);
        assert_eq!(meta.results.albums.len(), 2);
    }

    #[test]
    fn folds_case_and_yo() {
        assert_eq!(fold("  Ёлка — ЛЁД!  "), "елка лед");
        assert_eq!(fold("foo—bar"), "foobar");
        assert_eq!(fold("   "), "");
        assert_eq!(
            fold_artists(&[
                ArtistRef {
                    id: String::new(),
                    name: "Ёлка".into(),
                },
                ArtistRef {
                    id: String::new(),
                    name: "   ".into(),
                },
                ArtistRef {
                    id: String::new(),
                    name: "ЛЁД!".into(),
                },
            ]),
            "елка лед"
        );
    }

    #[test]
    fn links() {
        let p = |u: &str| parse_link(u);
        assert_eq!(
            p("https://open.spotify.com/intl-de/track/4cOdK2wGLETKBW3PvgPWqT?si=x"),
            Some(LinkTarget::Track("4cOdK2wGLETKBW3PvgPWqT".into()))
        );
        assert_eq!(
            p("https://open.spotify.com/album/1ATL5GLyefJaxhQzSPVrLX"),
            Some(LinkTarget::Album("1ATL5GLyefJaxhQzSPVrLX".into()))
        );
        assert_eq!(
            p("https://music.yandex.ru/album/123/track/456"),
            Some(LinkTarget::Track("ym_456".into()))
        );
        assert_eq!(
            p("https://music.yandex.com/users/someone/playlists/1001"),
            Some(LinkTarget::Playlist("ym_someone_1001".into()))
        );
        assert_eq!(
            p("https://youtu.be/dQw4w9WgXcQ"),
            Some(LinkTarget::YouTube("dQw4w9WgXcQ".into()))
        );
        assert_eq!(
            p("https://music.youtube.com/watch?v=dQw4w9WgXcQ&list=x"),
            Some(LinkTarget::YouTube("dQw4w9WgXcQ".into()))
        );
        assert_eq!(
            p("https://drxwnify.pages.dev/track/yt%3AdQw4w9WgXcQ?n=x"),
            Some(LinkTarget::YouTube("dQw4w9WgXcQ".into()))
        );
        assert_eq!(p("https://example.com/track/1"), None);
        // A shared link reads back as what was shared.
        let shared = share_text("album", "ym_123", "Альбом №1", "Кто-то");
        assert!(
            shared.starts_with(
                "Кто-то — Альбом №1\nhttps://drxwnify.pages.dev/album/ym_123?n=%D0%90"
            )
        );
        assert_eq!(link_page(&shared), Some(("album", "ym_123".to_string())));
        assert_eq!(
            url_in("Artist — Title https://youtu.be/dQw4w9WgXcQ."),
            Some("https://youtu.be/dQw4w9WgXcQ".into())
        );
    }
}
