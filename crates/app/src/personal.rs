//! Personal radio. One producer per queue, cancelled by a new playback request.
use super::*;
use crate::home::track_key;
use std::collections::{HashMap, VecDeque};
use std::time::Duration;
use tokio::task::JoinSet;
use tokio::time::timeout;

#[derive(Default)]
struct Taste {
    groups: [Vec<(String, String)>; 3],
    known: HashSet<String>,
    used: HashSet<String>,
    total: usize,
    cyr: usize,
}

fn cyr(s: &str) -> bool {
    s.chars().any(|c| ('Ѐ'..='ӿ').contains(&c))
}

fn taste(db: &mut rusqlite::Connection) -> rusqlite::Result<Taste> {
    let mut t = Taste::default();
    let artist = "JOIN song_artist_map m ON m.songId=s.id AND m.position=(SELECT min(position) FROM song_artist_map WHERE songId=s.id) JOIN artist a ON a.id=m.artistId";
    let heart = crate::lists::visible_heart(db);
    let id = "coalesce(nullif(a.spotifyId,''),a.id)";
    for (group,sql) in [
        format!("SELECT {id},a.name,s.title FROM song s {artist} WHERE {heart}"),
        format!("SELECT {id},a.name,'' FROM artist a WHERE a.bookmarkedAt IS NOT NULL"),
        format!("SELECT {id},a.name,s.title FROM (SELECT songId FROM event ORDER BY timestamp DESC LIMIT 600) e JOIN song s ON s.id=e.songId {artist}")
    ].into_iter().enumerate(){
        let mut st=db.prepare(&sql)?;
        let mut rows=st.query([])?;
        let mut counts=HashMap::new();
        while let Some(r)=rows.next()? {
            let (id,name,title):(String,String,String)=(r.get(0)?,r.get(1)?,r.get(2)?);
            if name.trim().is_empty(){continue}
            if group!=1 {
                t.total+=1;
                t.cyr+=usize::from(cyr(&name)||cyr(&title));
                t.known.insert(track_key(&name,&title));
            }
            if group==2 { *counts.entry((id,name)).or_insert(0usize)+=1; }
            else { t.groups[group].push((id,name)); }
        }
        if group==2 {
            let mut v:Vec<_>=counts.into_iter().collect();
            v.sort_unstable_by_key(|x|std::cmp::Reverse(x.1));
            t.groups[2]=v.into_iter().take(40).map(|x|x.0).collect();
        }
    }
    Ok(t)
}

fn catalog(id: &str) -> Option<String> {
    crate::home::catalog_id_of(id).or_else(|| id.starts_with("vkar_").then(|| id.to_owned()))
}
impl Taste {
    fn pick(&mut self, fast: bool) -> Vec<(String, String)> {
        let mut out = vec![];
        for pass in 0..2 {
            for group in &mut self.groups {
                crate::playback::shuffle_in_place(group);
                if fast {
                    group.sort_by_key(|x| catalog(&x.0).is_none());
                }
                for (id, name) in group.iter() {
                    let k = name.to_lowercase();
                    if self.used.insert(k) {
                        out.push((id.clone(), name.clone()));
                        if out.len() == 6 {
                            return out;
                        }
                    }
                }
            }
            if pass == 0 {
                self.used = out.iter().map(|(_, n)| n.to_lowercase()).collect();
            }
        }
        out
    }
}
#[derive(Default)]
struct Session {
    taste: Taste,
    ids: HashSet<String>,
    artists: HashMap<String, u8>,
    recent: HashSet<String>,
    older: Vec<Track>,
}

impl Session {
    fn accept(&mut self, t: Track, fresh: &mut Vec<Track>) {
        let Some(a) = t.artists.first() else { return };
        if t.id.is_empty()
            || t.id.starts_with("local:")
            || a.name.trim().is_empty()
            || (self.taste.total > 0
                && self.taste.cyr * 100 < 15 * self.taste.total
                && (cyr(&t.title) || t.artists.iter().any(|a| cyr(&a.name))))
        {
            return;
        }
        let key = track_key(&a.name, &t.title);
        let id = crate::downloads::canonical_id(&t.id).into_owned();
        if self.ids.contains(&id) || self.taste.known.contains(&key) {
            return;
        }
        let count = self.artists.entry(a.name.to_lowercase()).or_default();
        if *count >= 2 {
            return;
        }
        *count += 1;
        self.ids.insert(id);
        self.taste.known.insert(key);
        if self.recent.contains(&t.id) {
            self.older.push(t)
        } else {
            fresh.push(t)
        }
    }
}

async fn page(app: &App, id: &str) -> Option<ArtistPage> {
    timeout(Duration::from_secs(6), app.artist_for_radio(id))
        .await
        .ok()?
        .ok()
}
async fn deep(app: &App, p: &ArtistPage) -> Option<Track> {
    let releases = shuffled(p.releases.iter().filter(|r| !r.id.is_empty()).collect());
    let album = timeout(
        Duration::from_secs(6),
        app.catalog_album(&releases.first()?.id),
    )
    .await
    .ok()??;
    let mut tracks = shuffled(
        album
            .tracks
            .into_iter()
            .filter(|t| {
                t.artists.iter().any(|a| a.id == p.id)
                    && !p
                        .top_tracks
                        .iter()
                        .any(|x| x.id == t.id || x.title.eq_ignore_ascii_case(&t.title))
            })
            .collect(),
    );
    if tracks.iter().filter(|t| t.plays.is_some()).count() >= 4 && shuffled(vec![true, false])[0] {
        tracks.retain(|t| t.plays.is_some());
        tracks.sort_by_key(|t| t.plays);
        tracks.truncate(tracks.len() / 2);
        crate::playback::shuffle_in_place(&mut tracks);
    }
    tracks.pop()
}
async fn resolve_page(app: &App, (id, name): (String, String)) -> Option<ArtistPage> {
    let id = if let Some(id) = catalog(&id) {
        id
    } else {
        let sp = app.spotify_or_anonymous();
        let Ok(Ok(found)) = timeout(Duration::from_secs(6), sp.search_artists(&name, 10)).await
        else {
            return None;
        };
        let Some(a) = found
            .into_iter()
            .find(|a| crate::likes::cross_norm(&a.name) == crate::likes::cross_norm(&name))
        else {
            return None;
        };
        a.id
    };
    page(app, &id).await
}

async fn grow(app: App, seed: (String, String), later: bool) -> Vec<Track> {
    let Some(seed) = resolve_page(&app, seed).await else {
        return vec![];
    };
    let id = seed.id.clone();
    let mut near = shuffled(
        seed.related
            .iter()
            .filter(|a| !a.id.is_empty() && a.id != id)
            .take(20)
            .map(|a| a.id.clone())
            .collect(),
    );
    near.truncate(2);
    let mut pages = vec![];
    if near.is_empty() {
        pages.push(seed)
    } else {
        for k in &near {
            if let Some(p) = page(&app, k).await {
                pages.push(p)
            }
        }
    }
    let mut out = vec![];
    let mut extra = vec![];
    for p in &pages {
        let mut top = shuffled(p.top_tracks.iter().take(10).collect());
        if let Some(t) = top.pop() {
            out.push(t.clone())
        }
        let rare = if later { deep(&app, p).await } else { None };
        if let Some(t) = rare.or_else(|| top.pop().cloned()) {
            extra.push(t)
        }
    }
    if later
        && let Some(p) = pages.first()
        && let Some(next) = shuffled(
            p.related
                .iter()
                .filter(|a| !a.id.is_empty() && a.id != id && !near.contains(&a.id))
                .collect(),
        )
        .pop()
        && let Some(p) = page(&app, &next.id).await
        && let Some(t) = deep(&app, &p).await
    {
        extra.push(t)
    }
    out.extend(extra);
    out
}

// Keep a frontier of artists connected to the selected track. Never replace
// it with the listener's unrelated favourites when a request times out.
struct Station {
    root: (String, String),
    pending: VecDeque<(String, String)>,
    visited: HashSet<String>,
}

impl Station {
    fn new(t: &Track) -> Option<Self> {
        let a = t.artists.first()?;
        Some(Self {
            root: (a.id.clone(), a.name.clone()),
            pending: VecDeque::new(),
            visited: HashSet::new(),
        })
    }
    fn extend(&mut self, p: &ArtistPage) {
        self.visited.insert(p.id.clone());
        for a in shuffled(p.related.iter().take(20).collect()) {
            if self.pending.len() >= 48 {
                break;
            }
            if !a.id.is_empty()
                && !self.visited.contains(&a.id)
                && !self.pending.iter().any(|(id, _)| id == &a.id)
            {
                self.pending.push_back((a.id.clone(), a.name.clone()));
            }
        }
    }
    async fn seeds(&mut self, app: &App) -> Vec<(String, String)> {
        if self.pending.is_empty() {
            self.visited.clear();
            if let Some(p) = resolve_page(app, self.root.clone()).await {
                self.extend(&p);
            }
            if self.pending.is_empty() {
                return vec![self.root.clone()];
            }
        }
        let batch: Vec<_> = self.pending.drain(..self.pending.len().min(6)).collect();
        self.visited.extend(batch.iter().map(|(id, _)| id.clone()));
        batch
    }
}

async fn station_tracks(
    app: App,
    seed: (String, String),
    later: bool,
) -> (Vec<Track>, Option<ArtistPage>) {
    let Some(mut p) = resolve_page(&app, seed).await else {
        return (vec![], None);
    };
    let rare = if later { deep(&app, &p).await } else { None };
    let mut songs = shuffled(
        std::mem::take(&mut p.top_tracks)
            .into_iter()
            .take(10)
            .collect(),
    );
    if let Some(t) = rare {
        songs.insert(0, t);
    }
    (songs, Some(p))
}

impl App {
    async fn personal_mixes(&self) -> Vec<Track> {
        let Some(sp) = self.spotify() else {
            return vec![];
        };
        let Ok(lists) = sp.my_playlists(0, 50).await else {
            return vec![];
        };
        let mut out = vec![];
        for list in lists
            .items
            .into_iter()
            .filter(|p| {
                let title = p.name.to_lowercase();
                [
                    "daily mix",
                    "микс дня",
                    "discover weekly",
                    "release radar",
                    "открытия недели",
                    "радар новинок",
                ]
                .iter()
                .any(|k| title.contains(k))
            })
            .take(6)
        {
            if let Ok(page) = sp.playlist_tracks(&list.id, 0, 50).await {
                out.extend(page.items)
            }
        }
        shuffled(out)
    }

    pub fn start_for_you(
        &self,
        covers: Vec<Track>,
        chosen: Option<Track>,
    ) -> tokio::sync::oneshot::Receiver<bool> {
        let (ready, rx) = tokio::sync::oneshot::channel();
        let app = self.clone();
        let pb = &app.inner.playback;
        let ticket = pb.begin_personal();
        let mut cancel = pb.personal.subscribe();
        let handle = self.runtime();
        handle.spawn(async move{
            if *cancel.borrow_and_update()!=ticket{return}
            tokio::select! {
                _=cancel.changed()=>{},
                _=app.personal_queue(ticket,covers,chosen,ready)=>{app.inner.playback.finish_personal(ticket);}
            }
        });
        rx
    }

    async fn personal_queue(
        &self,
        ticket: u64,
        covers: Vec<Track>,
        chosen: Option<Track>,
        ready: tokio::sync::oneshot::Sender<bool>,
    ) {
        let pb = &self.inner.playback;
        let mut rx = self.now_playing();
        let mut ready = Some(ready);
        let mut session = Session::default();
        for t in &covers {
            session
                .ids
                .insert(crate::downloads::canonical_id(&t.id).into_owned());
        }
        let mut station = chosen.as_ref().and_then(Station::new);
        let mut started = false;
        if let Some(t) = chosen {
            session.artists.insert(
                t.artists
                    .first()
                    .map(|a| a.name.to_lowercase())
                    .unwrap_or_default(),
                1,
            );
            self.remember(std::iter::once(&t));
            if !pb.personal_push(ticket, vec![t], true) {
                return;
            }
            started = true;
            let _ = ready.take().unwrap().send(true);
        }
        session.taste = self
            .store()
            .call(|db| Ok(taste(db)?))
            .await
            .unwrap_or_default();
        let seen_path = self.profile().cache_dir().join("for-you-seen.json");
        let mut seen: VecDeque<String> = tokio::fs::read(&seen_path)
            .await
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        session.recent.extend(seen.iter().cloned());
        let mut fallback = shuffled(covers);
        let mut mixes_tried = false;
        if station.is_none() && session.taste.groups.iter().all(Vec::is_empty) {
            session.taste.groups[0].extend(
                fallback
                    .iter()
                    .filter_map(|t| t.artists.first())
                    .map(|a| (a.id.clone(), a.name.clone())),
            );
        }
        let mut empty = 0u32;
        for round in 0usize.. {
            if started {
                loop {
                    let (index, playing) = {
                        let n = rx.borrow_and_update();
                        (n.index.unwrap_or(0), n.playing)
                    };
                    let (_, len) = self.queue_position();
                    if len <= index + 1 || (playing && len <= index + 9) {
                        break;
                    }
                    if rx.changed().await.is_err() {
                        return;
                    }
                }
            }
            let mut seeds = if let Some(st) = station.as_mut() {
                st.seeds(self).await
            } else {
                session.taste.pick(round == 0)
            };
            let mut fresh = Vec::new();
            if seeds.is_empty() && !mixes_tried {
                mixes_tried = true;
                for t in timeout(Duration::from_secs(12), self.personal_mixes())
                    .await
                    .unwrap_or_default()
                {
                    session.accept(t, &mut fresh);
                    if fresh.len() == 35 {
                        break;
                    }
                }
            }
            let mut tasks = JoinSet::new();

            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            let mut produced = 0;
            loop {
                while tasks.len() < 4
                    && let Some(seed) = seeds.pop()
                {
                    let app = self.clone();
                    let focused = station.is_some();
                    tasks.spawn(async move {
                        if focused {
                            station_tracks(app, seed, round > 0).await
                        } else {
                            (grow(app, seed, round > 0).await, None)
                        }
                    });
                }
                if tasks.is_empty() {
                    break;
                }
                let result = if !started {
                    tokio::time::timeout_at(deadline, tasks.join_next())
                        .await
                        .ok()
                        .flatten()
                } else {
                    tasks.join_next().await
                };
                let expired = result.is_none();
                if let Some(Ok((tracks, page))) = result {
                    if let (Some(st), Some(p)) = (station.as_mut(), page) {
                        st.extend(&p);
                    }
                    let before = fresh.len();
                    for t in tracks {
                        session.accept(t, &mut fresh);
                        if station.is_some() && fresh.len() >= before + 2 {
                            break;
                        }
                    }
                    // Release small batches immediately when the queue is close to empty.
                    if started && !fresh.is_empty() {
                        let (pos, len) = self.queue_position();
                        if len <= pos + 2 || fresh.len() >= 6 {
                            let batch = ordered(std::mem::take(&mut fresh));
                            produced += batch.len();
                            seen.extend(batch.iter().map(|t| t.id.clone()));
                            self.remember(batch.iter());
                            if !pb.personal_push(ticket, batch, false) {
                                return;
                            }
                        }
                    }
                }
                if !started
                    && (fresh.len() >= 6 || expired || (tasks.is_empty() && seeds.is_empty()))
                {
                    if fresh.is_empty() {
                        // Emergency startup only: prefer new music. If the catalog is slow,
                        // use a diverse starter set even if every cover was heard.
                        let mut familiar = vec![];
                        for t in fallback.drain(..) {
                            if let Some(a) = t.artists.first()
                                && session.taste.known.contains(&track_key(&a.name, &t.title))
                            {
                                familiar.push(t);
                                continue;
                            }
                            session
                                .ids
                                .remove(crate::downloads::canonical_id(&t.id).as_ref());
                            session.accept(t, &mut fresh);
                            if fresh.len() == 6 {
                                break;
                            }
                        }
                        if fresh.is_empty() && session.older.is_empty() {
                            for t in familiar {
                                session
                                    .ids
                                    .remove(crate::downloads::canonical_id(&t.id).as_ref());
                                session
                                    .taste
                                    .known
                                    .remove(&track_key(&t.artists[0].name, &t.title));
                                session.accept(t, &mut fresh);
                                if fresh.len() == 6 {
                                    break;
                                }
                            }
                        }
                    }
                    if fresh.is_empty() {
                        fresh.append(&mut session.older);
                    }
                    if fresh.is_empty() {
                        if expired {
                            break;
                        }
                        continue;
                    }
                    let batch = ordered(std::mem::take(&mut fresh));
                    produced += batch.len();
                    seen.extend(batch.iter().map(|t| t.id.clone()));
                    self.remember(batch.iter());
                    if !pb.personal_push(ticket, batch, true) {
                        return;
                    }
                    started = true;
                    let _ = ready.take().unwrap().send(true);
                }
            }
            if fresh.is_empty() && produced == 0 {
                fresh.append(&mut session.older);
            }
            if !fresh.is_empty() {
                let batch = ordered(fresh);
                produced += batch.len();
                seen.extend(batch.iter().map(|t| t.id.clone()));
                self.remember(batch.iter());
                if !pb.personal_push(ticket, batch, !started) {
                    return;
                }
                started = true;
                if let Some(r) = ready.take() {
                    let _ = r.send(true);
                }
            }
            if produced == 0 {
                empty += 1;
                if !started {
                    break;
                }
                // Sparse catalogs can run out of artists. Relax the artist quota
                // only after repeated empty rounds, retaining track deduplication.
                if empty % 3 == 0 {
                    session.artists.clear();
                }
                tokio::time::sleep(Duration::from_millis(1500u64 << empty.min(5))).await;
            } else {
                empty = 0;
                while seen.len() > 1000 {
                    seen.pop_front();
                }
                if let Ok(bytes) = serde_json::to_vec(&seen) {
                    let _ = tokio::fs::write(&seen_path, bytes).await;
                }
            }
        }
        if let Some(r) = ready {
            let _ = r.send(false);
        }
    }
}

fn ordered(tracks: Vec<Track>) -> Vec<Track> {
    let mut artists = HashSet::new();
    let (mut first, rest): (Vec<_>, Vec<_>) = shuffled(tracks)
        .into_iter()
        .partition(|t| artists.insert(t.artists[0].name.to_lowercase()));
    first.extend(rest);
    first
}

#[cfg(test)]
mod tests {
    use super::*;
    use drx_catalog::model::ArtistRef;
    fn track(i: usize, a: usize) -> Track {
        Track {
            id: format!("t{i}"),
            title: format!("Song {i}"),
            artists: vec![ArtistRef {
                id: format!("a{a}"),
                name: format!("Artist {a}"),
            }],
            album: None,
            duration_ms: 0,
            isrc: None,
            explicit: false,
            plays: None,
        }
    }
    #[test]
    fn personal_diversity_and_repeat_filters() {
        let mut s = Session::default();
        let mut fresh = vec![];
        for i in 0..120 {
            s.accept(track(i, i % 12), &mut fresh);
        }
        assert_eq!(fresh.len(), 24);
        let list = ordered(fresh);
        assert_eq!(
            list[..12]
                .iter()
                .map(|t| &t.artists[0].id)
                .collect::<HashSet<_>>()
                .len(),
            12
        );
        let mut fresh = vec![];
        s.accept(track(1, 99), &mut fresh);
        s.taste.known.insert(track_key("Artist 98", "Song 200"));
        let mut alt = track(200, 98);
        alt.title.push_str(" (Remaster)");
        s.accept(alt, &mut fresh);
        assert!(fresh.is_empty());
        s.recent.insert("t500".into());
        s.accept(track(500, 100), &mut fresh);
        assert_eq!(s.older.len(), 1);
        assert!(fresh.is_empty());
    }
    #[test]
    fn personal_rotates_six_seeds() {
        let mut t = Taste::default();
        for i in 0..12 {
            t.groups[0].push((String::new(), i.to_string()));
        }
        let mut artists = t.pick(true);
        assert_eq!(artists.len(), 6);
        artists.extend(t.pick(false));
        assert_eq!(artists.into_iter().collect::<HashSet<_>>().len(), 12);
    }
    #[test]
    fn personal_profile_and_cancellation() {
        let d = tempfile::tempdir().unwrap();
        let app = App::start(
            drx_core::paths::Profile::at(d.path()),
            crate::EditionProfile::mini(),
        )
        .unwrap();
        let t = app
            .runtime()
            .block_on(app.store().call(|db| Ok(taste(db)?)))
            .unwrap();
        assert_eq!(t.total, 0);
        let pb = &app.inner.playback;
        let old = pb.begin_personal();
        let new = pb.begin_personal();
        assert!(!pb.personal_push(old, vec![track(1, 1)], true));
        pb.finish_personal(old);
        assert_eq!(*pb.personal.borrow(), new);
        pb.queue_clear_upcoming();
        assert!(!pb.personal_push(new, vec![track(2, 2)], false));
    }
}
#[cfg(test)]
#[test]
#[ignore = "queries public artist catalogs"]
fn personal_public_catalog() {
    let d = tempfile::tempdir().unwrap();
    let app = App::start(
        drx_core::paths::Profile::at(d.path()),
        crate::EditionProfile::mini(),
    )
    .unwrap();
    let mut s = Session::default();
    let mut fresh = vec![];
    app.runtime().block_on(async {
        let mut tasks = JoinSet::new();
        for id in [
            "4tZwfgrHOc3mvqYlEYSvVi",
            "5INjqkS1o8h1imAzPqGZBb",
            "3WrFJ7ztbogyGnTHbHJFl2",
            "4gzpq5DPGxSnKTe4SA8HAU",
            "6qqNVTkY8uBg9cP3Jd7DAH",
            "6mdiAmATAx73kdxrNrnlao",
        ] {
            tasks.spawn(grow(app.clone(), (id.to_owned(), String::new()), false));
            if tasks.len() >= 4 {
                for t in tasks.join_next().await.unwrap().unwrap() {
                    s.accept(t, &mut fresh);
                }
            }
        }
        while let Some(answer) = tasks.join_next().await {
            for t in answer.unwrap() {
                s.accept(t, &mut fresh);
            }
        }
    });
    eprintln!("{} tracks from {} artists", fresh.len(), s.artists.len());
    assert!(s.artists.len() > 5);
    assert!(s.artists.values().all(|n| *n <= 2));
}

#[cfg(test)]
#[test]
#[ignore = "queries public artist catalogs"]
fn station_from_selected_cover() {
    let d = tempfile::tempdir().unwrap();
    let app = App::start(
        drx_core::paths::Profile::at(d.path()),
        crate::EditionProfile::mini(),
    )
    .unwrap();
    app.runtime().block_on(async {
        let p = page(&app, "4tZwfgrHOc3mvqYlEYSvVi").await.unwrap();
        let chosen = &p.top_tracks[0];
        let mut st = Station::new(chosen).unwrap();
        assert_eq!(st.root.0, p.id);
        let first = st.seeds(&app).await;
        assert_eq!(first.len(), 6);
        assert!(
            first
                .iter()
                .all(|(id, _)| p.related.iter().any(|a| &a.id == id))
        );
        let mut fresh = vec![];
        let mut session = Session::default();
        for seed in first.iter().take(3) {
            let (tracks, page) = station_tracks(app.clone(), seed.clone(), false).await;
            if let Some(page) = page {
                st.extend(&page);
            }
            for t in tracks {
                session.accept(t, &mut fresh);
            }
        }
        let next = st.seeds(&app).await;
        assert!(!next.is_empty());
        assert!(
            next.iter()
                .all(|(id, _)| !first.iter().any(|(old, _)| id == old))
        );
        eprintln!(
            "{} accepted tracks, {} related artists ready for next batch",
            fresh.len(),
            next.len()
        );
        assert!(!fresh.is_empty());
    });
}
