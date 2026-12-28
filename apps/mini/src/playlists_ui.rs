//! Own playlists in Mini: «+» in the library makes one and opens it, the playlist page renames and deletes it,
//! the track menu puts a track into one («Добавить в плейлист…», pc/ Dialogs) and, on an own playlist's page,
//! moves a row up or down or takes it out.

use crate::{MainWindow, PlaylistPick};
use drx_app::App;
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::cell::{Cell, RefCell};
use std::collections::HashSet;

struct PendingAdd {
    /// Snapshot of tracks to add; empty while `loading` is true.
    tracks: Vec<drx_catalog::model::Track>,
    /// Playlist id that must not be offered or picked (no adding a playlist into itself).
    exclude_id: Option<String>,
    /// True while `ask_add_list` is still reading the source list's tracks off the UI thread.
    loading: bool,
}

impl PendingAdd {
    fn ready_status(&self, target_id: Option<&str>) -> Result<(), &'static str> {
        if self.loading {
            return Err("Треки ещё загружаются");
        }
        if self.tracks.is_empty() {
            return Err("Нет треков для добавления");
        }
        if let Some(target) = target_id
            && (target.is_empty() || self.exclude_id.as_deref() == Some(target))
        {
            return Err(if target.is_empty() {
                "Не выбран плейлист"
            } else {
                "Нельзя добавить плейлист в самого себя"
            });
        }
        Ok(())
    }
}

thread_local! {
    static EDITING_ROW: Cell<bool> = const { Cell::new(false) };
    /// The own playlist the open page shows (id, name).
    static OPEN: RefCell<Option<(String, String)>> = const { RefCell::new(None) };
    /// Monotonic token for the open dialog request so stale async replies cannot overwrite a newer dialog.
    static DIALOG_SEQ: Cell<u64> = const { Cell::new(0) };
    /// The tracks «Добавить в плейлист» is for (snapshotted so page navigation never drops them).
    static PENDING: RefCell<PendingAdd> = const {
        RefCell::new(PendingAdd {
            tracks: Vec::new(),
            exclude_id: None,
            loading: false,
        })
    };
}

fn next_dialog_seq() -> u64 {
    DIALOG_SEQ.with(|s| {
        let next = s.get().wrapping_add(1);
        s.set(next);
        next
    })
}

fn is_active_add_dialog(ui: &MainWindow, seq: u64) -> bool {
    DIALOG_SEQ.with(|s| s.get() == seq) && ui.get_dialog_kind() == "add"
}

fn clear_pending() {
    PENDING.with(|p| {
        *p.borrow_mut() = PendingAdd {
            tracks: Vec::new(),
            exclude_id: None,
            loading: false,
        };
    });
}

pub fn wire(ui: &MainWindow, app: &App) {
    const LOCK: &str = "playlistEditLock";
    let page = ui.global::<crate::PageState>();
    page.set_playlist_locked(app.pref_bool(LOCK).unwrap_or(true));
    let (a, w) = (app.clone(), ui.as_weak());
    page.on_toggle_playlist_lock(move || {
        let Some(ui) = w.upgrade() else { return };
        let page = ui.global::<crate::PageState>();
        let locked = !page.get_playlist_locked();
        if a.set_pref(LOCK, drx_core::prefs::PrefValue::Bool(locked)).is_ok() {
            page.set_playlist_locked(locked);
            ui.set_toast(if locked { "Плейлисты защищены от изменений" } else { "Редактирование плейлистов разрешено" }.into());
        } else {
            ui.set_toast("Не удалось сохранить настройку".into());
        }
    });
    let (a, w) = (app.clone(), ui.as_weak());
    ui.global::<crate::PageState>()
        .on_move_playlist_row(move |from, to| {
            if let Some(ui) = w.upgrade()
                && from != to
                && from >= 0
                && to >= 0
            {
                edit_row(&ui, &a, i64::from(from), i64::from(to) - i64::from(from));
            }
        });
    let (app2, ui_w) = (app.clone(), ui.as_weak());
    ui.on_create_playlist(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        match app2.runtime().block_on(app2.create_playlist("")) {
            Ok(id) => {
                ui.invoke_library_panel_changed();
                let name = playlist_name(&app2, &id);
                crate::nav::go_playlist(&ui, &app2, &id, &name);
            }
            Err(e) => ui.set_toast(format!("Не удалось создать плейлист: {e}").into()),
        }
    });
    let ui_w = ui.as_weak();
    ui.on_rename_view(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        if ui.global::<crate::PageState>().get_playlist_locked() { return; }
        let Some((_, name)) = OPEN.with(|o| o.borrow().clone()) else {
            return;
        };
        next_dialog_seq();
        clear_pending();
        ui.set_dialog_title("Переименовать плейлист".into());
        ui.set_dialog_subtitle("".into());
        ui.set_dialog_text(name.into());
        ui.set_dialog_kind("rename".into());
    });
    let ui_w = ui.as_weak();
    ui.on_delete_view(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        if ui.global::<crate::PageState>().get_playlist_locked() { return; }
        let Some((_, name)) = OPEN.with(|o| o.borrow().clone()) else {
            return;
        };
        next_dialog_seq();
        clear_pending();
        ui.set_dialog_title("Удалить плейлист?".into());
        ui.set_dialog_subtitle(format!("«{name}» исчезнет, треки останутся в медиатеке").into());
        ui.set_dialog_kind("delete".into());
    });
    let (app2, ui_w) = (app.clone(), ui.as_weak());
    ui.on_dialog_confirm(move |text| {
        let Some(ui) = ui_w.upgrade() else { return };
        confirm(&ui, &app2, text.to_string());
    });
    let (app2, ui_w) = (app.clone(), ui.as_weak());
    ui.on_dialog_pick(move |id| {
        let Some(ui) = ui_w.upgrade() else { return };
        if ui.get_dialog_kind() == "send" {
            crate::friends_view::send_pending_music(&ui, &app2, &id);
            return;
        }
        if ui.get_dialog_kind() != "add" {
            return;
        }
        let target = id.to_string();
        if let Err(msg) = PENDING.with(|p| p.borrow().ready_status(Some(target.as_str()))) {
            ui.set_toast(msg.into());
            return;
        }
        let name = ui
            .get_dialog_items()
            .iter()
            .find(|p| p.id == id)
            .map(|p| (p.name.to_string(), p.has_all));
        if let Some((name, true)) = &name {
            ui.set_toast(format!("Уже в «{name}»").into());
            return;
        }
        add_pending(&ui, &app2, target, name.map(|n| n.0).unwrap_or_default());
    });
}

fn playlist_name(app: &App, id: &str) -> String {
    app.runtime()
        .block_on(app.local_playlist_choices(Vec::new()))
        .into_iter()
        .find(|p| p.id == id)
        .map(|p| p.name)
        .unwrap_or_default()
}

/// A page opened: an own playlist gets rename and delete.
pub fn page_opened(ui: &MainWindow, spec: Option<&drx_app::ListSpec>, title: &str) {
    let open = match spec {
        Some(drx_app::ListSpec::Playlist { id }) if drx_app::playlists::is_editable_id(id) => {
            Some((id.clone(), title.to_string()))
        }
        _ => None,
    };
    ui.set_view_can_edit(open.is_some());
    OPEN.with(|o| *o.borrow_mut() = open);
}

/// The own playlist the open page shows.
pub fn open_playlist() -> Option<String> {
    OPEN.with(|o| o.borrow().as_ref().map(|(id, _)| id.clone()))
}

fn pick_of(app: &App, c: drx_app::playlists::PlaylistChoice) -> PlaylistPick {
    let cover = c.cover.as_deref().and_then(|u| {
        crate::cover_r(
            app,
            u,
            crate::ROW_COVER,
            crate::theme_r(crate::ROW_COVER_R, crate::ROW_COVER, 40.0),
        )
    });
    PlaylistPick {
        id: c.id.into(),
        name: c.name.into(),
        count: crate::nav::tracks_word(c.count.max(0) as usize).into(),
        has_cover: cover.is_some(),
        cover: cover.unwrap_or_default(),
        has_all: c.has_all,
    }
}

fn filter_choices(
    choices: Vec<drx_app::playlists::PlaylistChoice>,
    exclude_id: Option<&str>,
    seen_ids: &mut HashSet<String>,
) -> Vec<drx_app::playlists::PlaylistChoice> {
    choices
        .into_iter()
        .filter(|c| exclude_id != Some(c.id.as_str()) && seen_ids.insert(c.id.clone()))
        .collect()
}

async fn append_spotify_choices(
    app: App,
    ui_w: slint::Weak<MainWindow>,
    seq: u64,
    mut choices: Vec<drx_app::playlists::PlaylistChoice>,
    exclude_id: Option<String>,
    mut seen: HashSet<String>,
) {
    let spotify = filter_choices(
        app.spotify_playlist_choices().await,
        exclude_id.as_deref(),
        &mut seen,
    );
    if spotify.is_empty() {
        return;
    }
    choices.extend(spotify);
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = ui_w.upgrade() else { return };
        if !is_active_add_dialog(&ui, seq) {
            return;
        }
        let items: Vec<PlaylistPick> = choices.into_iter().map(|c| pick_of(&app, c)).collect();
        ui.set_dialog_items(ModelRc::new(VecModel::from(items)));
    });
}

/// «Добавить в плейлист…» for a track: the dialog with the listener's playlists.
pub fn ask_add(ui: &MainWindow, app: &App, track_id: String) {
    let Some(t) = app.runtime().block_on(app.known_track(&track_id)) else {
        return;
    };
    let seq = next_dialog_seq();
    let subtitle = format!("{} — {}", t.artist_names(), t.title);
    let id = t.id.clone();
    PENDING.with(|p| {
        *p.borrow_mut() = PendingAdd {
            tracks: vec![t],
            exclude_id: None,
            loading: false,
        };
    });
    ui.set_dialog_title("Добавить в плейлист".into());
    ui.set_dialog_subtitle(subtitle.into());
    ui.set_dialog_text("".into());
    ui.set_dialog_items(ModelRc::new(VecModel::from(Vec::<PlaylistPick>::new())));
    ui.set_dialog_kind("add".into());
    let (app2, ui_w) = (app.clone(), ui.as_weak());
    app.runtime().spawn(async move {
        let mut seen = HashSet::new();
        let local = filter_choices(app2.local_playlist_choices(vec![id]).await, None, &mut seen);
        let local_copy = local.clone();
        let (app3, ui_w2) = (app2.clone(), ui_w.clone());
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = ui_w2.upgrade() else { return };
            if !is_active_add_dialog(&ui, seq) {
                return;
            }
            let items: Vec<PlaylistPick> =
                local_copy.into_iter().map(|c| pick_of(&app3, c)).collect();
            ui.set_dialog_items(ModelRc::new(VecModel::from(items)));
        });
        append_spotify_choices(app2, ui_w, seq, local, None, seen).await;
    });
}

/// «Добавить в плейлист…» for a whole list: snapshots its current tracks without per-track UI lookups,
/// then opens the existing «add» dialog. Local playlists appear without waiting for Spotify.
pub fn ask_add_list(ui: &MainWindow, app: &App, handle: drx_app::ListHandle, title: String) {
    let snapshot = match app.list_snapshot(handle) {
        Ok(s) => s,
        Err(e) => {
            ui.set_toast(format!("Не получилось: {e}").into());
            return;
        }
    };
    if let drx_app::playlists::ListSnapshot::Remote { tracks, .. } = &snapshot
        && tracks.is_empty()
    {
        ui.set_toast("В списке нет треков".into());
        return;
    }
    let label = title.trim();
    let label = if label.is_empty() {
        "Список".to_string()
    } else {
        label.to_string()
    };
    let seq = next_dialog_seq();
    PENDING.with(|p| {
        *p.borrow_mut() = PendingAdd {
            tracks: Vec::new(),
            exclude_id: None,
            loading: true,
        };
    });
    ui.set_dialog_title("Добавить в плейлист".into());
    ui.set_dialog_subtitle(format!("{label} — загрузка…").into());
    ui.set_dialog_text("".into());
    ui.set_dialog_items(ModelRc::new(VecModel::from(Vec::<PlaylistPick>::new())));
    ui.set_dialog_kind("add".into());
    let (app2, ui_w) = (app.clone(), ui.as_weak());
    app.runtime().spawn(async move {
        let (tracks, exclude_id) = match app2.resolve_list_snapshot(snapshot).await {
            Ok((tracks, exclude_id)) if !tracks.is_empty() => (tracks, exclude_id),
            Ok(_) => {
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = ui_w.upgrade() else { return };
                    if !is_active_add_dialog(&ui, seq) {
                        return;
                    }
                    next_dialog_seq();
                    clear_pending();
                    ui.set_dialog_kind("".into());
                    ui.set_toast("В списке нет треков".into());
                });
                return;
            }
            Err(e) => {
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = ui_w.upgrade() else { return };
                    if !is_active_add_dialog(&ui, seq) {
                        return;
                    }
                    next_dialog_seq();
                    clear_pending();
                    ui.set_dialog_kind("".into());
                    ui.set_toast(format!("Не получилось: {e}").into());
                });
                return;
            }
        };
        let track_ids: Vec<String> = tracks.iter().map(|t| t.id.clone()).collect();
        let count = tracks.len();
        let mut seen = HashSet::new();
        let local = filter_choices(
            app2.local_playlist_choices(track_ids).await,
            exclude_id.as_deref(),
            &mut seen,
        );
        let local_copy = local.clone();
        let exclude_copy = exclude_id.clone();
        let (app3, ui_w2) = (app2.clone(), ui_w.clone());
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = ui_w2.upgrade() else { return };
            if !is_active_add_dialog(&ui, seq) {
                return;
            }
            PENDING.with(|p| {
                *p.borrow_mut() = PendingAdd {
                    tracks,
                    exclude_id: exclude_copy,
                    loading: false,
                };
            });
            ui.set_dialog_subtitle(format!("{label} · {}", crate::nav::tracks_word(count)).into());
            let items: Vec<PlaylistPick> =
                local_copy.into_iter().map(|c| pick_of(&app3, c)).collect();
            ui.set_dialog_items(ModelRc::new(VecModel::from(items)));
        });
        append_spotify_choices(app2, ui_w, seq, local, exclude_id, seen).await;
    });
}

fn add_pending(ui: &MainWindow, app: &App, playlist: String, name: String) {
    let tracks = PENDING.with(|p| {
        let mut p = p.borrow_mut();
        if p.ready_status(Some(playlist.as_str())).is_err() {
            return Vec::new();
        }
        p.exclude_id = None;
        std::mem::take(&mut p.tracks)
    });
    if tracks.is_empty() {
        return;
    }
    next_dialog_seq();
    ui.set_dialog_kind("".into());
    let (app2, ui_w) = (app.clone(), ui.as_weak());
    app.runtime().spawn(async move {
        let res = app2.add_to_playlist(&playlist, tracks).await;
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = ui_w.upgrade() else { return };
            ui.set_toast(
                match res {
                    Ok(0) => format!("Уже в «{name}»"),
                    Ok(1) => format!("Добавлено в «{name}»"),
                    Ok(n) => format!("Добавлено в «{name}»: {}", crate::nav::tracks_word(n)),
                    Err(e) => format!("Не добавилось: {e}"),
                }
                .into(),
            );
            ui.invoke_library_panel_changed();
        });
    });
}

fn confirm(ui: &MainWindow, app: &App, text: String) {
    match ui.get_dialog_kind().as_str() {
        "add" => {
            if let Err(msg) = PENDING.with(|p| p.borrow().ready_status(None)) {
                ui.set_toast(msg.into());
                return;
            }
            // A new playlist with the tracks in it.
            match app.runtime().block_on(app.create_playlist(&text)) {
                Ok(id) => {
                    let name = playlist_name(app, &id);
                    ui.set_toast(format!("Создан «{name}»").into());
                    add_pending(ui, app, id, name);
                }
                Err(e) => ui.set_toast(format!("Не удалось создать плейлист: {e}").into()),
            }
        }
        "rename" => {
            let Some((id, _)) = OPEN.with(|o| o.borrow().clone()) else {
                return;
            };
            let name = text.trim().to_string();
            if name.is_empty() {
                return;
            }
            match app.runtime().block_on(app.rename_playlist(&id, &name)) {
                Ok(()) => {
                    ui.set_dialog_kind("".into());
                    ui.set_view_title(name.clone().into());
                    OPEN.with(|o| *o.borrow_mut() = Some((id, name)));
                    ui.invoke_library_panel_changed();
                }
                Err(e) => ui.set_toast(format!("Не переименовалось: {e}").into()),
            }
        }
        "unfriend" => crate::friends_view::remove_open(ui, app),
        "delete" => {
            let Some((id, name)) = OPEN.with(|o| o.borrow().clone()) else {
                return;
            };
            next_dialog_seq();
            clear_pending();
            ui.set_dialog_kind("".into());
            match app.runtime().block_on(app.delete_playlist(&id)) {
                Ok(()) => {
                    ui.invoke_library_panel_changed();
                    ui.set_toast(format!("Плейлист «{name}» удалён").into());
                    crate::nav::go_home(ui, app);
                }
                Err(e) => ui.set_toast(format!("Не удалилось: {e}").into()),
            }
        }
        _ => {}
    }
}

/// A zero delta is reserved for the explicit “remove” menu action.
/// The drag callback never enters this path with equal positions.
pub fn edit_row(ui: &MainWindow, app: &App, index: i64, delta: i64) {
        if ui.global::<crate::PageState>().get_playlist_locked() { return; }
    let Some(id) = open_playlist() else { return };
    let Some(len) = crate::nav::songs().map(|m| m.len() as i64) else {
        return;
    };
    if !(0..len).contains(&index)
        || !(0..len).contains(&(index + delta))
        || EDITING_ROW.replace(true)
    {
        return;
    }
    let (a, w) = (app.clone(), ui.as_weak());
    app.runtime().spawn(async move {
        let res = if delta == 0 {
            a.remove_from_playlist(&id, index).await
        } else {
            a.move_in_playlist(&id, index, index + delta).await
        };
        let _ = w.upgrade_in_event_loop(move |ui| {
            EDITING_ROW.set(false);
            match res {
                Ok(()) => {
                    crate::nav::reload_if(&ui, &a, &drx_app::ListSpec::Playlist { id });
                    ui.invoke_library_panel_changed();
                }
                Err(e) => ui.set_toast(format!("Не получилось: {e}").into()),
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choice(id: &str) -> drx_app::playlists::PlaylistChoice {
        drx_app::playlists::PlaylistChoice {
            id: id.into(),
            name: id.into(),
            count: 0,
            cover: None,
            has_all: false,
        }
    }

    fn track(id: &str) -> drx_catalog::model::Track {
        drx_catalog::model::Track {
            id: id.into(),
            title: id.into(),
            artists: Vec::new(),
            album: None,
            duration_ms: 0,
            isrc: None,
            explicit: false,
            plays: None,
        }
    }

    #[test]
    fn filter_choices_excludes_self_and_duplicates() {
        let mut seen = HashSet::new();
        let out = filter_choices(
            vec![
                choice("LPself"),
                choice("LPother"),
                choice("LPother"),
                choice("sp:abc"),
            ],
            Some("LPself"),
            &mut seen,
        );
        let ids: Vec<&str> = out.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["LPother", "sp:abc"]);

        let sp = filter_choices(
            vec![choice("sp:abc"), choice("sp:self"), choice("sp:new")],
            Some("sp:self"),
            &mut seen,
        );
        let sp_ids: Vec<&str> = sp.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(sp_ids, ["sp:new"]);
    }

    #[test]
    fn pending_add_guards_loading_empty_and_self_target() {
        let mut p = PendingAdd {
            tracks: Vec::new(),
            exclude_id: Some("LPself".into()),
            loading: true,
        };
        assert!(p.ready_status(None).is_err());
        assert!(p.ready_status(Some("LPother")).is_err());

        p.loading = false;
        assert!(p.ready_status(None).is_err());

        p.tracks.push(track("t1"));
        assert!(p.ready_status(None).is_ok());
        assert!(p.ready_status(Some("")).is_err());
        assert!(p.ready_status(Some("LPself")).is_err());
        assert!(p.ready_status(Some("LPother")).is_ok());
    }
}
