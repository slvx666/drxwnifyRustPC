//! The search page in Mini: suggestions under the field, then results by section (search.rs in the core).
//! Results are kept per query and place, so «back» returns to them without asking again.

use crate::{HomeCard, MainWindow, SongItem, SourceChip, Suggestion};
use drx_app::{App, SearchOutcome, SearchSource};
use drx_catalog::model::Image;
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::{Duration, Instant};
use tokio::task::AbortHandle;

/// Search cards are decoded at their drawn size.
const CARD: u32 = 144;
const TOP: u32 = 104;

struct Shown {
    query: String,
    source: SearchSource,
    outcome: SearchOutcome,
    expanded: bool,
}

const CACHE_LIMIT: usize = 5;
const CACHE_TTL: Duration = Duration::from_secs(90);
const MAX_CACHED_QUERY_LEN: usize = 2048;

#[derive(PartialEq)]
struct CacheKey {
    query: String,
    source: SearchSource,
    hide_explicit: bool,
    sources: Vec<(SearchSource, String)>,
}

struct Cached {
    key: CacheKey,
    at: Instant,
    outcome: SearchOutcome,
}

#[derive(Default)]
struct SearchCache {
    entries: VecDeque<Cached>,
}

impl SearchCache {
    fn get(&mut self, key: &CacheKey, now: Instant) -> Option<SearchOutcome> {
        self.entries
            .retain(|entry| now.saturating_duration_since(entry.at) < CACHE_TTL);
        let idx = self.entries.iter().position(|entry| entry.key == *key)?;
        let entry = self.entries.remove(idx)?;
        let outcome = entry.outcome.clone();
        self.entries.push_back(entry);
        Some(outcome)
    }

    fn insert(&mut self, key: CacheKey, outcome: SearchOutcome, now: Instant) {
        if outcome.is_empty() || outcome.partial || key.query.len() > MAX_CACHED_QUERY_LEN {
            return;
        }
        self.entries.retain(|entry| {
            now.saturating_duration_since(entry.at) < CACHE_TTL && entry.key != key
        });
        while self.entries.len() >= CACHE_LIMIT {
            self.entries.pop_front();
        }
        self.entries.push_back(Cached {
            key,
            at: now,
            outcome,
        });
    }
}

thread_local! {
    static SHOWN: RefCell<Option<Shown>> = const { RefCell::new(None) };
    static CACHE: RefCell<SearchCache> = const { RefCell::new(SearchCache { entries: VecDeque::new() }) };
    static GENERATION: Cell<u64> = const { Cell::new(0) };
    static SEARCH: RefCell<Option<AbortHandle>> = const { RefCell::new(None) };
    static SUGGEST: RefCell<Option<AbortHandle>> = const { RefCell::new(None) };
    static SOURCES: RefCell<Vec<SearchSource>> = const { RefCell::new(Vec::new()) };
    static TYPED: Cell<u64> = const { Cell::new(0) };
    /// Card and track models (covers arrive later and fill rows/cards in place).
    static MODELS: RefCell<Vec<Rc<VecModel<HomeCard>>>> = const { RefCell::new(Vec::new()) };
    static TRACK_MODEL: RefCell<Option<Rc<VecModel<SongItem>>>> = const { RefCell::new(None) };
}

/// The page was left: its results and cards are let go (a few recent searches stay in the cache for «back»).
pub fn release(ui: &MainWindow) {
    close_suggestions(ui);
    GENERATION.with(|n| n.set(n.get().wrapping_add(1)));
    SEARCH.with(|task| {
        if let Some(task) = task.take() {
            task.abort();
        }
    });
    if SHOWN.with(|s| s.borrow_mut().take()).is_some() {
        ui.set_search_top_kind("".into());
        ui.set_search_top_title("".into());
        ui.set_search_top_sub("".into());
        ui.set_search_top_cover_url("".into());
        ui.set_search_top_has_cover(false);
        ui.set_search_tracks_total(0);
        ui.set_search_expanded(false);
        MODELS.with(|m| m.borrow_mut().clear());
        TRACK_MODEL.with(|m| *m.borrow_mut() = None);
        ui.set_search_tracks(ModelRc::default());
        ui.set_search_artists(ModelRc::default());
        ui.set_search_albums(ModelRc::default());
        ui.set_search_playlists(ModelRc::default());
        ui.set_search_top_cover(slint::Image::default());
    }
}

/// A cover drawn at `size` logical px; `round` = a circle (artists), else the theme's corners (rows: small ones).
fn cover(app: &App, images: &[Image], size: u32, round: bool) -> Option<slint::Image> {
    let url = drx_catalog::model::best_image(images, 300)?.url.clone();
    let (decoded, shown, max) = if size == crate::ROW_COVER {
        (size, 44.0, 8.0)
    } else {
        (size, size as f32, 100.0)
    };
    let r = if round {
        decoded as f32 / 2.0
    } else {
        crate::theme_r(max, decoded, shown)
    };
    crate::cover_r(app, &url, decoded, r)
}

/// While typing: the history (field empty) or matching history + suggestions, a little after the last key.
pub fn typing(ui: &MainWindow, app: &App, text: String) {
    close_suggestions(ui);
    let n = TYPED.with(|t| {
        t.set(t.get() + 1);
        t.get()
    });
    let (ui_w, app2) = (ui.as_weak(), app.clone());
    slint::Timer::single_shot(std::time::Duration::from_millis(220), move || {
        if TYPED.with(|t| t.get()) != n {
            return;
        }
        let (app3, ui_w2) = (app2.clone(), ui_w.clone());
        let task = app2.runtime().spawn(async move {
            let (history, online) = app3.search_suggestions(&text).await;
            let empty = text.trim().is_empty();
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = ui_w2.upgrade() else { return };
                if TYPED.with(|t| t.get()) != n {
                    return;
                }
                SUGGEST.with(|slot| slot.take());
                let items: Vec<Suggestion> = history
                    .into_iter()
                    .map(|t| Suggestion {
                        text: t.into(),
                        history: true,
                    })
                    .chain(online.into_iter().map(|t| Suggestion {
                        text: t.into(),
                        history: false,
                    }))
                    .collect();
                ui.set_suggest_history_only(empty);
                ui.set_suggest_open(!items.is_empty());
                ui.set_suggestions(ModelRc::new(VecModel::from(items)));
            });
        });
        SUGGEST.with(|slot| slot.replace(Some(task.abort_handle())));
    });
}

/// Hides suggestions (a search started).
pub fn close_suggestions(ui: &MainWindow) {
    TYPED.with(|t| t.set(t.get() + 1));
    SUGGEST.with(|slot| {
        if let Some(task) = slot.take() {
            task.abort();
        }
    });
    ui.set_suggest_open(false);
}

fn chips_from(sources: &[(SearchSource, String)], current: SearchSource) -> Vec<SourceChip> {
    SOURCES.with(|s| *s.borrow_mut() = sources.iter().map(|(s, _)| *s).collect());
    sources
        .iter()
        .map(|(s, label)| SourceChip {
            label: label.clone().into(),
            selected: *s == current,
        })
        .collect()
}

/// Shows results for `query` in `source`: from the cache, or searches (the page says «Ищу…» meanwhile).
pub fn show(ui: &MainWindow, app: &App, query: &str, source: SearchSource) {
    release(ui);
    ui.set_search_note("".into());
    let query = query.trim();
    let generation = GENERATION.with(Cell::get);
    let sources = app.search_sources();
    ui.set_view_title("Поиск".into());
    ui.set_view_subtitle(format!("«{query}»").into());
    ui.set_search_chips(ModelRc::new(VecModel::from(chips_from(&sources, source))));
    let key = CacheKey {
        query: query.to_owned(),
        source,
        hide_explicit: app.hide_explicit(),
        sources,
    };
    if let Some(o) = CACHE.with(|c| c.borrow_mut().get(&key, Instant::now())) {
        fill(ui, app, query, source, o);
        return;
    }
    ui.set_search_state("loading".into());
    SHOWN.with(|s| {
        *s.borrow_mut() = Some(Shown {
            query: query.to_string(),
            source,
            outcome: SearchOutcome::default(),
            expanded: false,
        })
    });
    let (app2, ui_w, q) = (app.clone(), ui.as_weak(), query.to_string());
    let task = app.runtime().spawn(async move {
        let (worker, weak, text) = (app2.clone(), ui_w.clone(), q.clone());
        let res = app2
            .search_progressive(&q, source, move |snapshot| {
                let (app, ui, q, outcome) =
                    (worker.clone(), weak.clone(), text.clone(), snapshot.clone());
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = ui.upgrade() else { return };
                    if GENERATION.with(Cell::get) == generation && ui.get_view_search() {
                        fill(&ui, &app, &q, source, outcome);
                    }
                });
            })
            .await;
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = ui_w.upgrade() else { return };
            if GENERATION.with(Cell::get) != generation || !ui.get_view_search() {
                return;
            }
            SEARCH.with(|task| task.take());
            match res {
                Ok(o) => {
                    if o.partial {
                        ui.set_search_note("Получены не все результаты".into());
                    } else if !o.is_empty() && key.query.len() <= MAX_CACHED_QUERY_LEN {
                        CACHE.with(|c| c.borrow_mut().insert(key, o.clone(), Instant::now()));
                    }
                    fill(&ui, &app2, &q, source, o);
                }
                Err(e) => {
                    let keep_shown = SHOWN.with(|s| {
                        s.borrow().as_ref().is_some_and(|x| {
                            x.query == q && x.source == source && !x.outcome.is_empty()
                        })
                    });
                    if keep_shown {
                        ui.set_search_note("Получены не все результаты".into());
                    } else {
                        // Provider diagnostics can contain signed URLs. A short action
                        // and the selected service are all the listener needs here.
                        let message = match e.to_string().as_str() {
                            "Время поиска истекло" => "Сервис не успел ответить",
                            "Аудиоисточник выключен" => {
                                "Источник выключен в настройках"
                            }
                            "Не удалось открыть ссылку" | "Не удалось раскрыть ссылку Spotify" => {
                                "Не удалось открыть ссылку"
                            }
                            _ if source == SearchSource::Library => "Не удалось открыть медиатеку",
                            _ => "Не удалось загрузить результаты",
                        };
                        ui.set_search_state(message.into());
                    }
                }
            }
        });
    });
    SEARCH.with(|slot| slot.replace(Some(task.abort_handle())));
}

fn fill(ui: &MainWindow, app: &App, query: &str, source: SearchSource, o: SearchOutcome) {
    let expanded = SHOWN.with(|s| {
        s.borrow()
            .as_ref()
            .filter(|x| x.query == query && x.source == source)
            .is_some_and(|x| x.expanded)
    });
    SHOWN.with(|s| {
        *s.borrow_mut() = Some(Shown {
            query: query.to_string(),
            source,
            outcome: o,
            expanded,
        })
    });
    render(ui, app);
}

/// Draws the page from the shown outcome (also when covers arrive).
pub fn render(ui: &MainWindow, app: &App) {
    SHOWN.with(|s| {
        let s = s.borrow();
        let Some(x) = s.as_ref() else { return };
        let r = &x.outcome.results;
        let nothing = r.tracks.is_empty()
            && r.artists.is_empty()
            && r.albums.is_empty()
            && r.playlists.is_empty();
        ui.set_search_state(
            if nothing && x.outcome.partial {
                "Не все источники ответили"
            } else if nothing {
                "empty"
            } else {
                ""
            }
            .into(),
        );
        ui.set_view_subtitle(
            if x.outcome.from_link {
                "По ссылке".to_string()
            } else {
                format!("«{}»", x.query.trim())
            }
            .into(),
        );

        // Best result: an artist whose name is the query, else the first track (from a link: what it names).
        let q = drx_app::fold(&x.query);
        let artist_hit = r.artists.first().filter(|a| {
            drx_app::fold(&a.name) == q || (x.outcome.from_link && r.tracks.is_empty())
        });
        if let Some(a) = artist_hit {
            ui.set_search_top_kind("artist".into());
            ui.set_search_top_title(a.name.clone().into());
            ui.set_search_top_sub("Исполнитель".into());
            set_top_cover(ui, app, &a.images, true);
        } else if let Some(t) = r.tracks.first() {
            ui.set_search_top_kind("track".into());
            ui.set_search_top_title(t.title.clone().into());
            ui.set_search_top_sub(format!("Трек · {}", t.artist_names()).into());
            set_top_cover(
                ui,
                app,
                t.album.as_ref().map(|a| a.images.as_slice()).unwrap_or(&[]),
                false,
            );
        } else {
            ui.set_search_top_kind("".into());
        }

        let shown = if x.expanded {
            r.tracks.len()
        } else {
            r.tracks.len().min(4)
        };
        let tracks: Vec<SongItem> = r
            .tracks
            .iter()
            .take(shown)
            .enumerate()
            .map(|(i, t)| {
                let c = t
                    .album
                    .as_ref()
                    .and_then(|a| cover(app, &a.images, crate::ROW_COVER, false));
                SongItem {
                    id: t.id.clone().into(),
                    title: t.title.clone().into(),
                    artists: t.artist_names().into(),
                    duration: crate::fmt_time(t.duration_ms as f64 / 1000.0).into(),
                    liked: false,
                    downloaded: app.is_downloaded(&t.id),
                    index: i as i32 + 1,
                    has_cover: c.is_some(),
                    cover: c.unwrap_or_default(),
                    plays: t.plays.map(crate::group_digits).unwrap_or_default().into(),
                    artist_id: t
                        .artists
                        .first()
                        .map(|a| a.id.clone())
                        .unwrap_or_default()
                        .into(),
                    album_id: t
                        .album
                        .as_ref()
                        .map(|a| a.id.clone())
                        .unwrap_or_default()
                        .into(),
                }
            })
            .collect();
        let track_model = Rc::new(VecModel::from(tracks));
        ui.set_search_tracks(ModelRc::from(track_model.clone()));
        TRACK_MODEL.with(|m| *m.borrow_mut() = Some(track_model));
        ui.set_search_tracks_total(r.tracks.len() as i32);
        ui.set_search_expanded(x.expanded);

        let card = |id: &str, title: &str, sub: String, images: &[Image], round: bool| {
            let c = cover(app, images, CARD, round);
            HomeCard {
                id: id.into(),
                title: title.into(),
                subtitle: sub.into(),
                has_cover: c.is_some(),
                cover: c.unwrap_or_default(),
                album: true,
            }
        };
        let artists: Vec<HomeCard> = r
            .artists
            .iter()
            .map(|a| card(&a.id, &a.name, "Исполнитель".into(), &a.images, true))
            .collect();
        let albums: Vec<HomeCard> = r
            .albums
            .iter()
            .map(|a| {
                let by = a
                    .artists
                    .iter()
                    .map(|x| x.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                let year = a.date.as_deref().and_then(|d| d.get(..4));
                let sub = match year {
                    Some(y) if !by.is_empty() => format!("{y} · {by}"),
                    Some(y) => y.to_string(),
                    None => by,
                };
                card(&a.id, &a.name, sub, &a.images, false)
            })
            .collect();
        let playlists: Vec<HomeCard> = r
            .playlists
            .iter()
            .map(|p| {
                let sub = match (&p.owner, p.total) {
                    (Some(o), _) => o.clone(),
                    (None, n) if n > 0 => crate::nav::tracks_word(n as usize),
                    _ => "Плейлист".into(),
                };
                card(&p.id, &p.name, sub, &p.images, false)
            })
            .collect();
        let models: Vec<Rc<VecModel<HomeCard>>> = vec![
            Rc::new(VecModel::from(artists)),
            Rc::new(VecModel::from(albums)),
            Rc::new(VecModel::from(playlists)),
        ];
        ui.set_search_artists(ModelRc::from(models[0].clone()));
        ui.set_search_albums(ModelRc::from(models[1].clone()));
        ui.set_search_playlists(ModelRc::from(models[2].clone()));
        MODELS.with(|m| *m.borrow_mut() = models);
    });
}

fn set_top_cover(ui: &MainWindow, app: &App, images: &[Image], round: bool) {
    let url = drx_catalog::model::best_image(images, 300)
        .map(|i| i.url.clone())
        .unwrap_or_default();
    ui.set_search_top_cover_url(url.into());
    match cover(app, images, TOP, round) {
        Some(c) => {
            ui.set_search_top_cover(c);
            ui.set_search_top_has_cover(true);
        }
        None => ui.set_search_top_has_cover(false),
    }
}

/// Covers arrived: fill the cards still waiting (strips keep their scroll position), the top card and rows.
pub fn refresh_covers(ui: &MainWindow, app: &App) {
    if !ui.get_view_search() {
        return;
    }
    SHOWN.with(|s| {
        let s = s.borrow();
        let Some(x) = s.as_ref() else { return };
        let r = &x.outcome.results;
        let rounds = [true, false, false];
        let lists: [Vec<&[Image]>; 3] = [
            r.artists.iter().map(|a| a.images.as_slice()).collect(),
            r.albums.iter().map(|a| a.images.as_slice()).collect(),
            r.playlists.iter().map(|p| p.images.as_slice()).collect(),
        ];
        MODELS.with(|m| {
            for ((model, images), round) in m.borrow().iter().zip(lists.iter()).zip(rounds) {
                for (i, imgs) in images.iter().enumerate() {
                    if model.row_data(i).is_some_and(|c| !c.has_cover)
                        && let Some(c) = cover(app, imgs, CARD, round)
                        && let Some(mut card) = model.row_data(i)
                    {
                        card.cover = c;
                        card.has_cover = true;
                        model.set_row_data(i, card);
                    }
                }
            }
        });
    });
    if !ui.get_search_top_has_cover() {
        let url = ui.get_search_top_cover_url().to_string();
        let round = ui.get_search_top_kind() == "artist";
        let r = if round {
            TOP as f32 / 2.0
        } else {
            crate::theme_r(100.0, TOP, TOP as f32)
        };
        if !url.is_empty()
            && let Some(c) = crate::cover_r(app, &url, TOP, r)
        {
            ui.set_search_top_cover(c);
            ui.set_search_top_has_cover(true);
        }
    }
    // Fill only newly decoded track covers in place (keeps strip scroll positions intact).
    SHOWN.with(|s| {
        let s = s.borrow();
        let Some(x) = s.as_ref() else { return };
        let shown = if x.expanded {
            x.outcome.results.tracks.len()
        } else {
            x.outcome.results.tracks.len().min(4)
        };
        TRACK_MODEL.with(|tm| {
            let tm = tm.borrow();
            let Some(model) = tm.as_ref() else { return };
            for (i, t) in x.outcome.results.tracks.iter().take(shown).enumerate() {
                if let Some(mut row) = model.row_data(i)
                    && !row.has_cover
                    && let Some(c) = t
                        .album
                        .as_ref()
                        .and_then(|a| cover(app, &a.images, crate::ROW_COVER, false))
                {
                    row.cover = c;
                    row.has_cover = true;
                    model.set_row_data(i, row);
                }
            }
        });
    });
}

/// Which place a chip stands for.
pub fn source_at(i: usize) -> Option<SearchSource> {
    SOURCES.with(|s| s.borrow().get(i).copied())
}

pub fn current() -> Option<(String, SearchSource)> {
    SHOWN.with(|s| s.borrow().as_ref().map(|x| (x.query.clone(), x.source)))
}

pub fn toggle_expanded(ui: &MainWindow, app: &App) {
    SHOWN.with(|s| {
        if let Some(x) = s.borrow_mut().as_mut() {
            x.expanded = !x.expanded;
        }
    });
    render(ui, app);
}

/// Plays the found tracks from `i` (VK ones with their URLs).
pub fn play(app: &App, i: usize) -> Option<String> {
    SHOWN.with(|s| {
        let s = s.borrow();
        let x = s.as_ref()?;
        let id = x.outcome.playable.get(i)?.track.id.clone();
        app.play_found(x.outcome.playable.clone(), i);
        Some(id)
    })
}

/// What the best-result card does: an artist opens, a track plays.
pub enum Top {
    Artist(String),
    Track,
}

pub fn top(ui: &MainWindow) -> Option<Top> {
    match ui.get_search_top_kind().as_str() {
        "artist" => SHOWN.with(|s| {
            s.borrow()
                .as_ref()?
                .outcome
                .results
                .artists
                .first()
                .map(|a| Top::Artist(a.id.clone()))
        }),
        "track" => Some(Top::Track),
        _ => None,
    }
}

pub fn artist_id(i: usize) -> Option<String> {
    SHOWN.with(|s| {
        s.borrow()
            .as_ref()?
            .outcome
            .results
            .artists
            .get(i)
            .map(|a| a.id.clone())
    })
}

pub fn album_id(i: usize) -> Option<String> {
    SHOWN.with(|s| {
        s.borrow()
            .as_ref()?
            .outcome
            .results
            .albums
            .get(i)
            .map(|a| a.id.clone())
    })
}

/// A playlist result: its id, title, cover URL and whether it is the library's.
pub fn playlist(i: usize) -> Option<(String, String, Option<String>, bool)> {
    SHOWN.with(|s| {
        let s = s.borrow();
        let x = s.as_ref()?;
        let p = x.outcome.results.playlists.get(i)?;
        Some((
            p.id.clone(),
            p.name.clone(),
            drx_catalog::model::best_image(&p.images, 300).map(|i| i.url.clone()),
            x.outcome.library || x.outcome.library_playlists.contains(&p.id),
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use drx_catalog::model::{ArtistRef, Track};

    fn key(query: &str, source: SearchSource, hide_explicit: bool) -> CacheKey {
        CacheKey {
            query: query.into(),
            source,
            hide_explicit,
            sources: vec![
                (SearchSource::All, "Везде".into()),
                (SearchSource::Audius, "Audius".into()),
                (SearchSource::Bandcamp, "Bandcamp".into()),
            ],
        }
    }

    fn outcome(id: &str, partial: bool) -> SearchOutcome {
        let mut out = SearchOutcome {
            partial,
            ..Default::default()
        };
        out.results.tracks.push(Track {
            id: id.into(),
            title: "Song".into(),
            artists: vec![ArtistRef {
                id: String::new(),
                name: "Artist".into(),
            }],
            album: None,
            duration_ms: 1000,
            isrc: None,
            explicit: false,
            plays: None,
        });
        out
    }

    #[test]
    fn cache_rejects_partial_empty_and_oversized_queries() {
        let now = Instant::now();
        let mut cache = SearchCache::default();
        let k = key("q", SearchSource::Audius, false);
        cache.insert(
            key("empty", SearchSource::Audius, false),
            SearchOutcome::default(),
            now,
        );
        cache.insert(
            key("part", SearchSource::Audius, false),
            outcome("1", true),
            now,
        );
        cache.insert(
            key(
                &"x".repeat(MAX_CACHED_QUERY_LEN + 1),
                SearchSource::Audius,
                false,
            ),
            outcome("2", false),
            now,
        );
        assert!(cache.entries.is_empty());
        cache.insert(k, outcome("ok", false), now);
        assert_eq!(cache.entries.len(), 1);
    }

    #[test]
    fn cache_bounds_lru_replaces_duplicates_and_expires() {
        let base = Instant::now();
        let mut cache = SearchCache::default();
        for i in 0..CACHE_LIMIT {
            cache.insert(
                key(&format!("q{i}"), SearchSource::Bandcamp, false),
                outcome(&i.to_string(), false),
                base,
            );
        }
        // Touch q0 so q1 becomes the least recently used entry.
        assert!(
            cache
                .get(
                    &key("q0", SearchSource::Bandcamp, false),
                    base + Duration::from_secs(10)
                )
                .is_some()
        );
        cache.insert(
            key("q5", SearchSource::Bandcamp, false),
            outcome("5", false),
            base + Duration::from_secs(11),
        );
        assert_eq!(cache.entries.len(), CACHE_LIMIT);
        assert!(
            cache
                .get(
                    &key("q1", SearchSource::Bandcamp, false),
                    base + Duration::from_secs(12)
                )
                .is_none()
        );
        assert!(
            cache
                .get(
                    &key("q0", SearchSource::Bandcamp, false),
                    base + Duration::from_secs(12)
                )
                .is_some()
        );

        // Duplicate key replaces instead of taking another slot.
        cache.insert(
            key("q0", SearchSource::Bandcamp, false),
            outcome("updated", false),
            base + Duration::from_secs(13),
        );
        assert_eq!(cache.entries.len(), CACHE_LIMIT);
        assert_eq!(
            cache
                .get(
                    &key("q0", SearchSource::Bandcamp, false),
                    base + Duration::from_secs(14)
                )
                .unwrap()
                .results
                .tracks[0]
                .id,
            "updated"
        );

        // Distinct source, explicit flag, and case stay separate.
        assert!(
            cache
                .get(
                    &key("q0", SearchSource::Audius, false),
                    base + Duration::from_secs(14)
                )
                .is_none()
        );
        assert!(
            cache
                .get(
                    &key("q0", SearchSource::Bandcamp, true),
                    base + Duration::from_secs(14)
                )
                .is_none()
        );
        assert!(
            cache
                .get(
                    &key("Q0", SearchSource::Bandcamp, false),
                    base + Duration::from_secs(14)
                )
                .is_none()
        );

        // TTL expires from insert time (not extended by reads).
        assert!(
            cache
                .get(
                    &key("q5", SearchSource::Bandcamp, false),
                    base + CACHE_TTL + Duration::from_secs(11)
                )
                .is_none()
        );
    }
}
