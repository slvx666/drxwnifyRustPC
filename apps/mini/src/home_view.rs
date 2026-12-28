//! The home page in Mini: the core's home feed as rows of cards. The saved feed shows at once; a stale one is
//! rebuilt behind the page and replaces it when ready.

use crate::{HomeCard, HomeSection, MainWindow};
use drx_app::{App, HomeFeed, HomeRowKind};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::cell::RefCell;
use std::rc::Rc;

/// Home cards are decoded at their drawn size (Mini memory budget: ~120 covers × 81 KB).
pub const CARD_COVER: u32 = 144;

thread_local! {
    static RANGE: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 4)) };
    static GRID_RANGE: std::cell::Cell<(usize,usize)> = const { std::cell::Cell::new((0, 0)) };
    static PICKS: RefCell<Vec<(usize, usize)>> = const { RefCell::new(Vec::new()) };
    static FEED: RefCell<Option<HomeFeed>> = const { RefCell::new(None) };
    /// «Друзья слушают» (Android: friends listening now on the home page): (their track, their name). When there
    /// are any, it is the first row.
    static FRIENDS: RefCell<Vec<(drx_catalog::model::Track, String)>> = const { RefCell::new(Vec::new()) };
}

/// Rows before the feed's (the friends row when someone listens now).
fn offset() -> usize {
    FRIENDS.with(|f| usize::from(!f.borrow().is_empty()))
}

fn friend_cards(app: &App) -> Vec<HomeCard> {
    FRIENDS.with(|f| {
        f.borrow()
            .iter()
            .map(|(t, name)| {
                let cover = t.album.as_ref().and_then(|a| card_cover(app, &a.images));
                HomeCard {
                    id: t.id.clone().into(),
                    title: t.title.clone().into(),
                    subtitle: format!("{name} · {}", t.artist_names()).into(),
                    has_cover: cover.is_some(),
                    cover: cover.unwrap_or_default(),
                    album: false,
                }
            })
            .collect()
    })
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Friends whose «now playing» is live, in the friends list's order.
fn live_friends(app: &App) -> Vec<(drx_catalog::model::Track, String)> {
    let Some(rx) = app.friends_state() else {
        return Vec::new();
    };
    let st = rx.borrow();
    let t = now_ms();
    st.friends
        .iter()
        .filter_map(|f| {
            let d = st.data.get(&f.pubkey)?;
            let n = d.now.as_ref().filter(|n| n.is_live(t))?;
            let name = d
                .name
                .clone()
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| f.name.clone());
            Some((
                drx_app::social::track_of(&n.track),
                crate::friends_view::plain(&name),
            ))
        })
        .collect()
}

/// Starts following the friends a little after launch and keeps the friends row current (at most every 2 s).
pub fn follow_friends(ui: &MainWindow, app: &App) {
    if app.friends().is_none() {
        return;
    }
    let (app2, ui_w) = (app.clone(), ui.as_weak());
    slint::Timer::single_shot(std::time::Duration::from_secs(3), move || {
        app2.start_friends_live();
        let Some(mut rx) = app2.friends_state() else {
            return;
        };
        let (app3, ui_w2) = (app2.clone(), ui_w.clone());
        app2.runtime().spawn(async move {
            loop {
                let (app4, ui_w3) = (app3.clone(), ui_w2.clone());
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = ui_w3.upgrade() else { return };
                    let live = live_friends(&app4);
                    let same = FRIENDS.with(|f| {
                        let f = f.borrow();
                        f.len() == live.len()
                            && f.iter()
                                .zip(&live)
                                .all(|(a, b)| a.0.id == b.0.id && a.1 == b.1)
                    });
                    if !same {
                        FRIENDS.with(|f| *f.borrow_mut() = live);
                        rebuild(&ui, &app4);
                    }
                });
                // Live means «played within the last minutes»: look again now and then even without news.
                let _ =
                    tokio::time::timeout(std::time::Duration::from_secs(60), rx.changed()).await;
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        });
    });
}

fn card_cover(app: &App, images: &[drx_catalog::model::Image]) -> Option<slint::Image> {
    let url = drx_catalog::model::best_image(images, 300)?.url.clone();
    crate::cover_r(
        app,
        &url,
        CARD_COVER,
        crate::theme_r(100.0, CARD_COVER, 144.0),
    )
}

/// The cards of every row: built when the feed changes; covers that arrive later update their card in place,
/// so a row the listener scrolled sideways keeps its position.
type Rows = (Rc<VecModel<HomeSection>>, Vec<Rc<VecModel<HomeCard>>>);

thread_local! {
    static MODEL: RefCell<Option<Rows>> = const { RefCell::new(None) };
}

fn recommendations(feed: &HomeFeed) -> Vec<(usize, usize)> {
    let mut ids = std::collections::HashSet::new();
    let mut artists = std::collections::HashSet::new();
    let mut picks = Vec::with_capacity(47);
    // Interleave personalized shelves, then fill a sparse library with familiar tracks.
    for diverse in [true, false] {
        for col in 0..feed.rows.iter().map(|r| r.tracks.len()).max().unwrap_or(0) {
            for (row, shelf) in feed.rows.iter().enumerate() {
                let Some(t) = shelf.tracks.get(col) else { continue };
                if t.id.is_empty() || ids.contains(t.id.as_str()) { continue; }
                if diverse && let Some(a) = t.artists.first() && !artists.insert(a.name.as_str()) { continue; }
                ids.insert(t.id.as_str());
                picks.push((row, col));
                if picks.len() == 47 { return picks; }
            }
        }
    }
    picks
}

fn refresh_grid(ui: &MainWindow, app: &App, reset: bool) {
    let grid = ui.global::<crate::HomeGrid>();
    let (start,end)=GRID_RANGE.get();
    let model = if reset { ModelRc::new(VecModel::from(vec![HomeCard::default(); PICKS.with(|p| p.borrow().len())])) } else { grid.get_picks() };
    FEED.with(|f| {
        let f = f.borrow();
        let Some(feed) = f.as_ref() else { return };
        PICKS.with(|p| {
            for (i, &(r, c)) in p.borrow().iter().enumerate() {
                let visible = (start..end).contains(&i);
                if !reset && !visible { continue; }
                if !reset && model.row_data(i).is_none_or(|v| v.has_cover) { continue; }
                let t = &feed.rows[r].tracks[c];
                if reset { app.remember_tracks(std::slice::from_ref(t)); }
                let cover = t.album.as_ref().filter(|_|visible).and_then(|a| card_cover(app, &a.images));
                if reset || cover.is_some() {
                    model.set_row_data(i, HomeCard { id:t.id.clone().into(), title:t.title.clone().into(),
                        subtitle:t.artist_names().into(), has_cover:cover.is_some(), cover:cover.unwrap_or_default(), album:false });
                }
            }
        });
    });
    if reset { grid.set_picks(model); }
}

pub fn wire(ui: &MainWindow, app: &App) {
    let (a, w) = (app.clone(), ui.as_weak());
    let (worker, win) = (app.clone(), ui.as_weak());
    ui.global::<crate::HomeGrid>().on_cover_range(move |start,end| {
        GRID_RANGE.set((start.max(0) as usize,end.max(0) as usize));
        if let Some(ui)=win.upgrade(){refresh_grid(&ui,&worker,false);}
    });
    ui.global::<crate::HomeGrid>().on_visible_rows(move |start, count| {
        let range = (start.max(0) as usize, count.max(1) as usize);
        if RANGE.replace(range) != range && let Some(ui) = w.upgrade() {
            refresh(&ui, &a);
        }
    });
    let a = app.clone();
    let window = ui.as_weak();
    ui.global::<crate::HomeGrid>().on_play(move |index| {
        let covers: Vec<_> = FEED.with(|f| {
            let feed = f.borrow();
            PICKS.with(|p| p.borrow().iter().filter_map(|&(r,c)| {
                feed.as_ref()?.rows.get(r)?.tracks.get(c).cloned()
            }).collect())
        });
        let chosen = if index < 0 { None } else {
            let Some(t) = covers.get(index as usize) else {return};
            Some(t.clone())
        };
        let ready = a.start_for_you(covers, chosen);
        if index < 0 {
            let w = window.clone();
            if let Some(ui) = w.upgrade() {
                ui.global::<crate::HomeGrid>().set_searching(true);
            }
            a.runtime().spawn(async move {
                let result = ready.await;
                let _ = w.upgrade_in_event_loop(move |ui| {
                    ui.global::<crate::HomeGrid>().set_searching(false);
                    if matches!(result, Ok(false)) {
                        ui.set_toast("Не удалось подобрать треки. Попробуйте ещё раз".into());
                    }
                });
            });
        }
    });
}

fn visible(index: usize) -> bool {
    let (start, count) = RANGE.get();
    index >= start && index < start + count
}

fn cards_of(app: &App, row: &drx_app::HomeRow, load: bool) -> Vec<HomeCard> {
    match row.kind {
        HomeRowKind::Tracks => row
            .tracks
            .iter()
            .map(|t| {
                let cover = t.album.as_ref().filter(|_| load).and_then(|a| card_cover(app, &a.images));
                HomeCard {
                    id: t.id.clone().into(),
                    title: t.title.clone().into(),
                    subtitle: t.artist_names().into(),
                    has_cover: cover.is_some(),
                    cover: cover.unwrap_or_default(),
                    album: false,
                }
            })
            .collect(),
        HomeRowKind::Albums => row
            .albums
            .iter()
            .map(|a| {
                let cover = if load { card_cover(app, &a.images) } else { None };
                let year = a.date.as_deref().and_then(|d| d.get(..4));
                HomeCard {
                    id: a.id.clone().into(),
                    title: a.name.clone().into(),
                    subtitle: match year {
                        Some(y) => format!("{} · {y}", a.artist),
                        None => a.artist.clone(),
                    }
                    .into(),
                    has_cover: cover.is_some(),
                    cover: cover.unwrap_or_default(),
                    album: true,
                }
            })
            .collect(),
    }
}

/// Builds the rows anew (the feed changed).
fn rebuild(ui: &MainWindow, app: &App) {
    let rows: Vec<Rc<VecModel<HomeCard>>> = FEED.with(|f| {
        f.borrow()
            .as_ref()
            .map(|feed| {
                feed.rows
                    .iter()
                    .enumerate().map(|(i, r)| Rc::new(VecModel::from(cards_of(app, r, visible(i + offset())))))
                    .collect()
            })
            .unwrap_or_default()
    });
    let sections: Vec<HomeSection> = FEED.with(|f| {
        f.borrow()
            .as_ref()
            .map(|feed| {
                feed.rows
                    .iter()
                    .zip(&rows)
                    .map(|(r, cards)| HomeSection {
                        title: r.title.clone().into(),
                        artist_id: r.artist_id.clone().unwrap_or_default().into(),
                        label: r.label.clone().unwrap_or_default().into(),
                        cards: ModelRc::from(cards.clone()),
                    })
                    .collect()
            })
            .unwrap_or_default()
    });
    let mut sections = sections;
    let mut rows = rows;
    let friends = friend_cards(app);
    if !friends.is_empty() {
        let cards = Rc::new(VecModel::from(friends));
        sections.insert(
            0,
            HomeSection {
                title: "Друзья слушают".into(),
                artist_id: "".into(),
                label: "".into(),
                cards: ModelRc::from(cards.clone()),
            },
        );
        rows.insert(0, cards);
    }
    let model = Rc::new(VecModel::from(sections));
    ui.set_home_sections(ModelRc::from(model.clone()));
    MODEL.with(|m| *m.borrow_mut() = Some((model, rows)));
}

/// Covers arrived: fills in the cards still waiting for theirs.
pub fn refresh(ui: &MainWindow, app: &App) {
    if !ui.get_view_home() { return; }
    refresh_grid(ui, app, false);
    MODEL.with(|m| {
        let m = m.borrow();
        let Some((_, rows)) = m.as_ref() else { return };
        let skip = offset();
        if skip == 1
            && let Some(cards) = rows.first()
        {
            for (i, card) in friend_cards(app).into_iter().enumerate() {
                if card.has_cover && cards.row_data(i).is_some_and(|c| !c.has_cover) {
                    cards.set_row_data(i, card);
                }
            }
        }
        FEED.with(|f| {
            let f = f.borrow();
            let Some(feed) = f.as_ref() else { return };
            for (i, (row, cards)) in feed.rows.iter().zip(rows.iter().skip(skip)).enumerate() {
                if !visible(i + skip) { continue; }
                for index in 0..cards.row_count() {
                    let Some(mut card) = cards.row_data(index) else { continue };
                    if card.has_cover { continue; }
                    let images = match row.kind {
                        HomeRowKind::Tracks => row.tracks.get(index).and_then(|t| t.album.as_ref()).map(|a| &a.images),
                        HomeRowKind::Albums => row.albums.get(index).map(|a| &a.images),
                    };
                    if let Some(cover) = images.and_then(|images| card_cover(app, images)) {
                        card.cover = cover;
                        card.has_cover = true;
                        cards.set_row_data(index, card);
                    }
                }
            }
        });
    });
}

fn set_feed(ui: &MainWindow, app: &App, feed: HomeFeed) {
    PICKS.with(|p| *p.borrow_mut() = recommendations(&feed));
    FEED.with(|f| *f.borrow_mut() = Some(feed));
    if ui.get_view_home() {
        refresh_grid(ui, app, true);
        rebuild(ui, app);
    }
}

pub fn release(ui: &MainWindow) {
    MODEL.with_borrow_mut(|m| *m = None);
    ui.set_home_sections(ModelRc::default());
    ui.global::<crate::HomeGrid>().set_picks(ModelRc::default());
}

/// Shows the saved feed and rebuilds it in the background when it is old (or always with `force`).
pub fn show(ui: &MainWindow, app: &App, force: bool) {
    let have = FEED.with(|f| f.borrow().is_some());
    if have {
        if MODEL.with_borrow(Option::is_none) {
            refresh_grid(ui, app, true);
            rebuild(ui, app);
        } else {
            refresh(ui, app);
        }
    }

    let empty = FEED.with(|f| f.borrow().as_ref().is_none_or(|x| x.rows.is_empty()));
    ui.set_view_subtitle(
        if empty {
            "Собираю подборки…"
        } else {
            "Подборки по вашим лайкам и прослушиваниям"
        }
        .into(),
    );
    let (app2, ui_w) = (app.clone(), ui.as_weak());
    app.runtime().spawn(async move {
        let picks = app2.quick_picks().await;
        if !have {
            let mut initial = app2.home_cached().unwrap_or_default();
            if let Some(row) = &picks { initial.rows.insert(0, row.clone()); }
            if !initial.rows.is_empty() {
                let a = app2.clone();
                let _ = ui_w.upgrade_in_event_loop(move |ui| {
                    if FEED.with(|f| f.borrow().is_none()) { set_feed(&ui, &a, initial); }
                });
            }
        }
        let res = app2.home(force).await.map(|mut feed| {
            feed.rows.sort_by_key(|r| match r.title.as_str() {
                "Новое у любимых" => 0,
                t if t.starts_with("Похоже на ") => 1,
                t if t.starts_with("Похожее в ") => 2,
                "Недавно слушали" => 3,
                _ => 4,
            });
            if let Some(row) = picks { feed.rows.insert(0, row); }
            feed
        });
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = ui_w.upgrade() else { return };
            match res {
                Ok(feed) => {
                    let same = FEED.with(|f| f.borrow().as_ref() == Some(&feed));
                    if !same {
                        set_feed(&ui, &app2, feed);
                    }
                    if ui.get_view_home() {
                        ui.set_view_subtitle("Подборки по вашим лайкам и прослушиваниям".into());
                    }
                }
                Err(e) => {
                    if ui.get_view_home() {
                        ui.set_view_subtitle(format!("Не удалось собрать подборки: {e}").into());
                    }
                }
            }
        });
    });
}

/// A track card was clicked: its row plays from that card.
/// «Случайное» (Android HomeViewModel.getRandomItem): a random track of the home rows plays, the rest of its row
/// after it. False when the feed is empty.
pub fn play_random(app: &App) -> bool {
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(7);
    let pick = FEED.with(|f| {
        let feed = f.borrow();
        let rows = &feed.as_ref()?.rows;
        let mut index = (seed as usize).checked_rem(rows.iter().map(|r| r.tracks.len()).sum())?;
        for row in rows {
            if index < row.tracks.len() { return Some((row.tracks.clone(), index)); }
            index -= row.tracks.len();
        }
        None
    });
    let Some((tracks, index)) = pick else { return false };
    app.play_tracks(tracks, index);
    true
}

pub fn play(app: &App, section: usize, card: usize) {
    if offset() == 1 && section == 0 {
        // A friend's track: just that one (what follows is theirs to choose).
        let t = FRIENDS.with(|f| f.borrow().get(card).map(|(t, _)| t.clone()));
        if let Some(t) = t {
            app.remember_tracks(std::slice::from_ref(&t));
            app.play_tracks(vec![t], 0);
        }
        return;
    }
    let Some(section) = section.checked_sub(offset()) else { return };
    let seed = FEED.with(|f| {
        let feed = f.borrow();
        let row = feed.as_ref()?.rows.get(section)?;
        if row.title != "Быстрый выбор" { return None; }
        row.tracks.get(card).cloned()
    });
    if let Some(seed) = seed {
        let a = app.clone();
        app.runtime().spawn(async move { let _ = a.play_radio(seed).await; });
        return;
    }
    let tracks = FEED.with(|f| {
        f.borrow()
            .as_ref()
            .and_then(|feed| feed.rows.get(section))
            .map(|r| r.tracks.clone())
    });
    if let Some(t) = tracks
        && card < t.len()
    {
        app.play_tracks(t, card);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drx_catalog::model::{ArtistRef, Track};

    #[test]
    fn grid_interleaves_shelves_and_fills_from_one_artist_without_duplicates() {
        let row = |ids: &[&str], artist: &str| drx_app::HomeRow {
            kind: HomeRowKind::Tracks, artist_id: None, label: None, title: artist.into(),
            albums: vec![], tracks: ids.iter().map(|id| Track {
                id: id.to_string(), title: id.to_string(), album: None, duration_ms: 0,
                isrc: None, explicit: false, plays: None,
                artists: vec![ArtistRef { id: artist.into(), name: artist.into() }],
            }).collect(),
        };
        let mut feed = HomeFeed::default();
        assert!(recommendations(&feed).is_empty());
        feed.rows.push(row(&["a", "a", "", "b"], "artist"));
        assert_eq!(recommendations(&feed), vec![(0, 0), (0, 3)]);
        feed.rows.push(row(&["c", "d", "e", "f", "g", "h", "i"], "other"));
        let picks = recommendations(&feed);
        assert_eq!(picks.len(), 9);
        assert_eq!(picks[..2], [(0, 0), (1, 0)]);
    }
}
