//! Hearts in Mini (pc/ Library.toggleLike / toggleSaved): song rows, the player bar and «Сейчас играет», the page
//! heading, and the like hotkey. Track writes are serialized per logical track.

use crate::MainWindow;
use drx_app::{App, ListSpec};
use drx_catalog::model::Source;
use drx_core::vk_exclusions::base;
use slint::{ComponentHandle, Model, ModelRc};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

fn key(id: &str) -> String {
    base(id).map_or_else(|| id.to_owned(), |vk| format!("src:VK:{vk}"))
}

fn same(a: &str, b: &str) -> bool {
    a == b || base(a).is_some_and(|vk| base(b).as_ref() == Some(&vk))
}

struct Pending {
    id: String,
    desired: bool,
    initial: bool,
    aliases: HashSet<String>,
}

/// What the open page's heading heart saves.
#[derive(Clone)]
enum Saveable {
    Album(String),
    Artist(String),
}

thread_local! {
    static WRITES: RefCell<HashMap<String, Pending>> = RefCell::new(HashMap::new());
    static READ: Cell<u64> = const { Cell::new(0) };
    static CURRENT: RefCell<String> = const { RefCell::new(String::new()) };
    static PAGE: RefCell<Option<Saveable>> = const { RefCell::new(None) };
}

pub fn wire(ui: &MainWindow, app: &App) {
    let (app2, ui_w) = (app.clone(), ui.as_weak());
    ui.on_like_song(move |id| {
        if let Some(ui) = ui_w.upgrade() {
            toggle(&ui, &app2, id.to_string());
        }
    });
    let (app2, ui_w) = (app.clone(), ui.as_weak());
    ui.on_toggle_now_like(move || {
        if let Some(ui) = ui_w.upgrade() {
            toggle_now(&ui, &app2);
        }
    });
    let (app2, ui_w) = (app.clone(), ui.as_weak());
    ui.on_toggle_view_save(move || {
        if let Some(ui) = ui_w.upgrade() {
            toggle_save(&ui, &app2);
        }
    });
}

/// The heart of the playing track (player buttons and the hotkey).
pub fn toggle_now(ui: &MainWindow, app: &App) {
    let id = ui.get_now_id().to_string();
    if !id.is_empty() {
        toggle(ui, app, id);
    }
}

pub fn sync_current(ui: &MainWindow, app: &App) {
    let id = ui.get_now_id();
    if CURRENT.with(|current| current.borrow().as_str() != id.as_str()) {
        now_changed(ui, app, id.to_string());
    }
}

fn pending(id: &str) -> Option<bool> {
    WRITES.with(|writes| writes.borrow().get(&key(id)).map(|w| w.desired))
}

pub fn toggle(ui: &MainWindow, app: &App, id: String) {
    if id.is_empty() {
        return;
    }
    sync_current(ui, app);
    let initial = shown_liked(ui, &id);
    let liked = !initial;
    if same(&ui.get_now_id(), &id) {
        READ.set(READ.get().wrapping_add(1));
    }
    let start = WRITES.with(|writes| {
        let mut writes = writes.borrow_mut();
        let k = key(&id);
        let start = !writes.contains_key(&k);
        let w = writes.entry(k).or_insert_with(|| Pending {
            id: id.clone(),
            desired: liked,
            initial,
            aliases: HashSet::new(),
        });
        w.desired = liked;
        w.id.clone_from(&id);
        w.aliases.insert(id.clone());
        start
    });
    apply(ui, &id, liked);
    if start {
        write(ui, app, id, liked);
    }
}

fn write(ui: &MainWindow, app: &App, id: String, liked: bool) {
    let (app2, ui_w) = (app.clone(), ui.as_weak());
    app.runtime().spawn(async move {
        let res = match app2.known_track(&id).await {
            Some(t) => app2.set_track_liked(&t, liked).await,
            None => Err(drx_app::AppError::Other("трек не найден".into())),
        };

        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = ui_w.upgrade() else { return };
            let k = key(&id);
            let Some(w) = WRITES.with(|writes| writes.borrow_mut().remove(&k)) else {
                return;
            };
            if w.desired != liked {
                let next = w.id.clone();
                let desired = w.desired;
                WRITES.with(|writes| writes.borrow_mut().insert(k, w));
                write(&ui, &app2, next, desired);
                return;
            }
            let actual = if res.is_err() { w.initial } else { liked };
            apply(&ui, &id, actual);
            for alias in w.aliases {
                if alias != id {
                    update_cached(&alias, actual);
                }
            }
            if actual != w.initial {
                crate::nav::reload_if(&ui, &app2, &ListSpec::LikedSongs);
                if app2.primary_likes().is_remote() {
                    crate::nav::reload_if(&ui, &app2, &app2.primary_likes());
                }
            }
            if let Err(e) = res {
                let message = if actual == liked {
                    format!("Изменение сохранено локально, но синхронизация не удалась: {e}")
                } else {
                    format!("Не удалось изменить отметку в медиатеке: {e}")
                };
                ui.set_toast(message.into());
            }
        });
    });
}

pub fn shown_liked(ui: &MainWindow, id: &str) -> bool {
    if let Some(liked) = pending(id) {
        return liked;
    }
    if same(&ui.get_now_id(), id) && CURRENT.with(|c| same(&c.borrow(), id)) {
        return ui.get_now_liked();
    }
    row_state(ui, id).unwrap_or(false)
}

fn row_state(ui: &MainWindow, id: &str) -> Option<bool> {
    if let Some(liked) = crate::nav::row_liked(id) {
        return Some(liked);
    }
    for m in models(ui) {
        if let Some(r) = m.iter().find(|r| same(&r.id, id)) {
            return Some(r.liked);
        }
    }
    ui.get_history_items()
        .iter()
        .find(|r| same(&r.song.id, id))
        .map(|r| r.song.liked)
}

fn models(ui: &MainWindow) -> [ModelRc<crate::SongItem>; 3] {
    [
        ui.get_search_tracks(),
        ui.get_artist_tracks(),
        ui.get_stats_tracks(),
    ]
}

/// Shows the new state in the player, every list model and the history.
fn apply(ui: &MainWindow, id: &str, liked: bool) {
    let now = ui.get_now_id();
    if same(&now, id) {
        if now != id {
            update_cached(&now, liked);
        }
        ui.set_now_liked(liked);
    }
    for m in models(ui) {
        for i in 0..m.row_count() {
            if let Some(mut r) = m.row_data(i)
                && same(&r.id, id)
                && r.liked != liked
            {
                r.liked = liked;
                m.set_row_data(i, r);
            }
        }
    }
    update_cached(id, liked);
    if base(id).is_some() {
        let aliases: HashSet<_> = ui
            .get_history_items()
            .iter()
            .filter(|r| r.song.id != id && same(&r.song.id, id))
            .map(|r| r.song.id.to_string())
            .collect();
        for alias in aliases {
            crate::history_view::set_liked(&alias, liked);
        }
    }
}

fn update_cached(id: &str, liked: bool) {
    crate::nav::set_row_liked(id, liked);
    if base(id).is_some() {
        let alternate = match id.strip_prefix("mfb:") {
            Some(raw) => raw.to_owned(),
            None => format!("mfb:{id}"),
        };
        crate::nav::set_row_liked(&alternate, liked);
    }
    crate::history_view::set_liked(id, liked);
}

/// The playing track changed: its heart from the library.
pub fn now_changed(ui: &MainWindow, app: &App, id: String) {
    ui.set_now_can_like(!id.is_empty());
    CURRENT.with(|c| c.replace(id.clone()));
    let revision = READ.get().wrapping_add(1);
    READ.set(revision);
    if let Some(liked) = pending(&id) {
        WRITES.with(|writes| {
            if let Some(w) = writes.borrow_mut().get_mut(&key(&id)) {
                w.aliases.insert(id.clone());
            }
        });
        apply(ui, &id, liked);
        return;
    }
    ui.set_now_liked(!id.is_empty() && row_state(ui, &id).unwrap_or(false));
    if id.is_empty() {
        return;
    }
    let (app2, ui_w) = (app.clone(), ui.as_weak());
    app.runtime().spawn(async move {
        let liked = app2.is_track_liked(&id).await;
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_w.upgrade()
                && revision == READ.get()
                && ui.get_now_id() == id.as_str()
            {
                // Live “My music” includes saved VK songs absent from the local snapshot.
                let on_vk = crate::nav::current().is_some_and(|p| matches!(p.spec, ListSpec::VkMyMusic | ListSpec::SpotifyLiked | ListSpec::YandexLiked));
                let from_vk = on_vk && crate::nav::row_liked(&id) == Some(true);
                if pending(&id).is_none() {
                    apply(&ui, &id, liked || from_vk);
                }
            }
        });
    });
}

/// A page opened: albums of a linked catalog can be saved, artists followed.
pub fn page_opened(ui: &MainWindow, app: &App, spec: Option<&ListSpec>) {
    let what = match spec {
        Some(ListSpec::CatalogAlbum { id }) if app.has_account(Source::of_id(id)) => {
            Some(Saveable::Album(id.clone()))
        }
        Some(ListSpec::Artist { id }) | Some(ListSpec::CatalogArtist { id }) => {
            Some(Saveable::Artist(id.clone()))
        }
        _ => None,
    };
    PAGE.with(|p| *p.borrow_mut() = what.clone());
    ui.set_view_can_save(what.is_some());
    ui.set_view_saved(false);
    let Some(what) = what else { return };
    let (app2, ui_w) = (app.clone(), ui.as_weak());
    let name = ui.get_view_title().to_string();
    app.runtime().spawn(async move {
        let saved = match &what {
            Saveable::Album(id) => app2.is_album_saved(id).await.unwrap_or(false),
            Saveable::Artist(id) => app2.is_artist_followed(id, &name).await,
        };
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = ui_w.upgrade() else { return };
            let same = PAGE.with(|p| match (&*p.borrow(), &what) {
                (Some(Saveable::Album(a)), Saveable::Album(b)) => a == b,
                (Some(Saveable::Artist(a)), Saveable::Artist(b)) => a == b,
                _ => false,
            });
            if same {
                ui.set_view_saved(saved);
            }
        });
    });
}

fn toggle_save(ui: &MainWindow, app: &App) {
    let Some(what) = PAGE.with(|p| p.borrow().clone()) else {
        return;
    };
    let saved = !ui.get_view_saved();
    ui.set_view_saved(saved);
    let name = ui.get_view_title().to_string();
    let photo = Some(ui.get_view_cover_url().to_string()).filter(|u| !u.is_empty());
    let (app2, ui_w) = (app.clone(), ui.as_weak());
    app.runtime().spawn(async move {
        let res = match &what {
            Saveable::Album(id) => app2.set_album_saved(id, saved).await,
            Saveable::Artist(id) => app2.set_artist_followed(id, &name, photo, saved).await,
        };
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = ui_w.upgrade() else { return };
            match res {
                Ok(()) => ui.set_toast(
                    match (&what, saved) {
                        (Saveable::Album(_), true) => "Альбом в медиатеке",
                        (Saveable::Album(_), false) => "Альбом убран из медиатеки",
                        (Saveable::Artist(_), true) => "Вы подписаны",
                        (Saveable::Artist(_), false) => "Подписка отменена",
                    }
                    .into(),
                ),
                Err(e) => {
                    ui.set_view_saved(!saved);
                    ui.set_toast(format!("Не получилось: {e}").into());
                }
            }
        });
    });
}
