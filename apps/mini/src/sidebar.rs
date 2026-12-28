use crate::{MainWindow, SideArtist};
use drx_app::App;
use slint::{ComponentHandle, ModelRc, VecModel};

pub fn track(ui: &MainWindow, app: &App, t: &drx_catalog::model::Track) {
    let side = ui.global::<SideArtist>();
    if side.get_track_id() == t.id.as_str() && !t.id.is_empty() {
        return;
    }
    side.set_track_id(t.id.clone().into());
    side.set_credits(ModelRc::new(VecModel::from(
        t.artists
            .iter()
            .map(|a| crate::SideCredit {
                name: a.name.clone().into(),
                id: a.id.clone().into(),
            })
            .collect::<Vec<_>>(),
    )));
    let (id, name) = t
        .artists
        .first()
        .map(|a| (a.id.clone(), a.name.clone()))
        .unwrap_or_default();
    let key = format!("{id}:{name}");
    if side.get_key() == key.as_str() {
        return;
    }
    side.set_key(key.clone().into());
    side.set_name(name.clone().into());
    side.set_details(Default::default());
    side.set_catalog_id(Default::default());
    side.set_photo_url(Default::default());
    side.set_photo(Default::default());
    side.set_has_photo(false);
    side.set_busy(false);
    side.set_followed(false);
    if name.is_empty() {
        return;
    }
    let (weak, worker) = (ui.as_weak(), app.clone());
    app.runtime().spawn(async move {
        let Some((cid, header)) = worker.playing_artist_header(&id, &name).await else {
            return;
        };
        let check = cid.clone();
        let other = weak.clone();
        let expected = key.clone();
        let _ = other.upgrade_in_event_loop(move |ui| {
            let side = ui.global::<SideArtist>();
            if side.get_key() != expected.as_str() {
                return;
            }
            side.set_details(header.subtitle.into());
            side.set_photo_url(header.image.unwrap_or_default().into());
            ui.invoke_images_changed();
        });
        let saved = worker.is_artist_followed(&check, &name).await;
        let _ = weak.upgrade_in_event_loop(move |ui| {
            let side = ui.global::<SideArtist>();
            if side.get_key() == key.as_str() {
                side.set_catalog_id(cid.into());
                side.set_followed(saved);
            }
        });
    });
}

pub fn image(ui: &MainWindow, app: &App) {
    let side = ui.global::<SideArtist>();
    let url = side.get_photo_url();
    if !side.get_has_photo()
        && !url.is_empty()
        && let Some(img) = crate::cover_r(app, &url, 480, 0.0)
    {
        side.set_photo(img);
        side.set_has_photo(true);
    }
}

pub fn bind(ui: &MainWindow, app: &App) {
    let (weak, worker) = (ui.as_weak(), app.clone());
    ui.global::<SideArtist>().on_follow(move || {
        let Some(ui) = weak.upgrade() else { return };
        let side = ui.global::<SideArtist>();
        let id = side.get_catalog_id().to_string();
        if id.is_empty() || side.get_busy() {
            return;
        }
        side.set_busy(true);
        let name = side.get_name().to_string();
        let photo = Some(side.get_photo_url().to_string()).filter(|u| !u.is_empty());
        let next = !side.get_followed();
        let (weak, app) = (ui.as_weak(), worker.clone());
        worker.runtime().spawn(async move {
            let result = app.set_artist_followed(&id, &name, photo, next).await;
            let _ = weak.upgrade_in_event_loop(move |ui| {
                let side = ui.global::<SideArtist>();
                if side.get_catalog_id() != id.as_str() {
                    return;
                }
                side.set_busy(false);
                if result.is_ok() {
                    side.set_followed(next);
                    ui.invoke_library_panel_changed();
                } else {
                    ui.set_toast("Не удалось изменить подписку".into());
                }
            });
        });
    });
}
