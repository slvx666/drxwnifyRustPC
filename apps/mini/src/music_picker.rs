use super::{REPLYING, open_peer};
use crate::{MainWindow, MusicChoice};
use drx_app::{App, LibraryKind, ListSpec, SearchSource, chats::ChatMusic};
use drx_catalog::model::{Source, Track, best_image};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::cell::RefCell;

#[derive(Clone)]
struct Choice {
    card: ChatMusic,
    folder: Option<ListSpec>,
    share: bool,
}

#[derive(Default)]
struct Picker {
    rows: Vec<Choice>,
    folder: Option<ListSpec>,
    serial: u64,
    task: Option<tokio::task::JoinHandle<()>>,
}
thread_local! { static STATE: RefCell<Picker> = RefCell::new(Picker::default()); }

pub(super) fn playlist(id: &str) -> ListSpec {
    let id = id.to_owned();
    match Source::of_id(&id) {
        Source::Vk => ListSpec::VkPlaylist { id },
        Source::Yandex => ListSpec::YandexPlaylist { id },
        Source::Spotify => ListSpec::SpotifyPlaylist { id },
    }
}

fn song(id: String, title: String, by: String, cover: Option<String>, duration_ms: i64) -> Choice {
    let id = id.strip_prefix("mfb:").unwrap_or(&id);
    let id = if id.len() == 11
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        format!("yt:{id}")
    } else if let Some(raw) = drx_core::vk_exclusions::base(id) {
        format!("src:VK:{raw}")
    } else {
        id.to_owned()
    };
    Choice {
        card: ChatMusic {
            kind: "track".into(),
            id,
            title,
            by,
            cover,
            duration_ms,
        },
        folder: None,
        share: true,
    }
}

fn track(t: &Track) -> Choice {
    song(
        t.id.clone(),
        t.title.clone(),
        t.artist_names(),
        t.album
            .as_ref()
            .and_then(|a| best_image(&a.images, 300))
            .map(|i| i.url.clone()),
        t.duration_ms as i64,
    )
}

fn collection(
    kind: &str,
    id: String,
    title: String,
    by: String,
    cover: Option<String>,
    folder: ListSpec,
    share: bool,
) -> Choice {
    Choice {
        card: ChatMusic {
            kind: kind.into(),
            id,
            title,
            by,
            cover,
            duration_ms: 0,
        },
        folder: Some(folder),
        share,
    }
}

fn results(found: drx_app::SearchOutcome) -> Vec<Choice> {
    let r = found.results;
    let mut out: Vec<_> = r.tracks.iter().map(track).collect();
    for a in r.albums {
        let by = a
            .artists
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        out.push(collection(
            "album",
            a.id.clone(),
            a.name,
            by,
            best_image(&a.images, 300).map(|i| i.url.clone()),
            ListSpec::CatalogAlbum { id: a.id },
            true,
        ));
    }
    for p in r.playlists {
        let local = found.library_playlists.contains(&p.id) || found.library;
        let spec = if local {
            ListSpec::Playlist { id: p.id.clone() }
        } else {
            playlist(&p.id)
        };
        out.push(collection(
            "playlist",
            p.id,
            p.name,
            p.owner.unwrap_or_default(),
            best_image(&p.images, 300).map(|i| i.url.clone()),
            spec,
            !local,
        ));
    }
    out
}

struct OpenList(App, drx_app::ListHandle);
impl Drop for OpenList {
    fn drop(&mut self) {
        self.0.close_list(self.1);
    }
}

async fn rows(app: &App, tab: i32, query: &str, folder: Option<ListSpec>) -> Vec<Choice> {
    let q = query.trim().to_lowercase();
    let matches = |a: &str, b: &str| {
        q.is_empty() || a.to_lowercase().contains(&q) || b.to_lowercase().contains(&q)
    };
    let mut out = Vec::new();
    if folder.is_some() || tab == 0 {
        let spec = folder.unwrap_or(ListSpec::RecentSongs);
        let remote = spec.is_remote();
        let list = OpenList(app.clone(), app.open_list(spec));
        let len = if remote {
            app.load_remote(list.1).await
        } else {
            app.list_len(list.1).await
        }
        .unwrap_or(0);
        for start in (0..len).step_by(128) {
            for s in app
                .list_rows(list.1, start..(start + 128).min(len))
                .await
                .unwrap_or_default()
            {
                if matches(&s.title, &s.artists) {
                    out.push(song(
                        s.id,
                        s.title,
                        s.artists,
                        s.thumbnail,
                        s.duration_s * 1000,
                    ));
                }
            }
            if out.len() >= 512 {
                break;
            }
        }
        return out;
    }
    if tab == 1 || q.is_empty() {
        let mut entries = app.library_entries().await.unwrap_or_default();
        entries.sort_by_key(|e| {
            if e.pinned {
                0
            } else if e.kind == LibraryKind::Playlist {
                1
            } else {
                2
            }
        });
        for e in entries {
            if !matches(&e.title, &e.subtitle) {
                continue;
            }
            let spec = match e.kind {
                LibraryKind::Liked => app.primary_likes(),
                LibraryKind::Playlist => ListSpec::Playlist { id: e.id.clone() },
                LibraryKind::Artist => ListSpec::Artist { id: e.id.clone() },
                LibraryKind::Album => ListSpec::Album { id: e.id.clone() },
                LibraryKind::Remote => match ListSpec::from_entry_id(&e.id) {
                    Some(s) => s,
                    None => continue,
                },
                _ => continue,
            };
            let (kind, id, share) = match &spec {
                ListSpec::CatalogAlbum { id } | ListSpec::Album { id } => {
                    ("album", id.clone(), true)
                }
                ListSpec::CatalogArtist { id } | ListSpec::Artist { id } => {
                    ("artist", id.clone(), true)
                }
                ListSpec::SpotifyPlaylist { id }
                | ListSpec::YandexPlaylist { id }
                | ListSpec::VkPlaylist { id } => ("playlist", id.clone(), true),
                _ => ("playlist", e.id, false),
            };
            out.push(collection(
                kind,
                id,
                e.title,
                e.subtitle,
                e.thumbnail,
                spec,
                share,
            ));
        }
    }
    if !q.is_empty() {
        let source = if tab == 2 {
            SearchSource::All
        } else {
            SearchSource::Library
        };
        if let Ok(found) = app.search_page(query, source).await {
            out.extend(results(found));
        }
    }
    let mut seen = std::collections::HashSet::new();
    out.retain(|c| seen.insert((c.card.kind.clone(), c.card.id.clone())));
    out
}

pub(super) fn wire(ui: &MainWindow, app: &App) {
    let (weak, a) = (ui.as_weak(), app.clone());
    ui.on_picker_load(move |tab, q, index| {
        let Some(ui) = weak.upgrade() else { return };
        let (serial, folder) = STATE.with_borrow_mut(|s| {
            if let Some(task) = s.task.take() {
                task.abort();
            }
            s.serial += 1;
            if index == -1 {
                s.folder = None;
            }
            if index >= 0 {
                s.folder = s.rows.get(index as usize).and_then(|c| c.folder.clone());
            }
            s.rows = Vec::new();
            (s.serial, s.folder.clone())
        });
        ui.set_picker_items(ModelRc::default());
        ui.set_picker_folder(folder.is_some());
        if tab < 0 {
            return;
        }
        ui.set_picker_status("Загрузка…".into());
        let (worker, w) = (a.clone(), ui.as_weak());
        let task = a.runtime().spawn(async move {
            if !q.is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            }
            let data = rows(&worker, tab, &q, folder).await;
            let _ = w.upgrade_in_event_loop(move |ui| {
                if !ui.get_picker_open() || STATE.with_borrow(|s| s.serial != serial) {
                    return;
                }
                let items: Vec<_> = data
                    .iter()
                    .map(|c| MusicChoice {
                        title: c.card.title.clone().into(),
                        by: if c.card.duration_ms > 0 {
                            format!(
                                "{} · {}",
                                c.card.by,
                                crate::fmt_time(c.card.duration_ms as f64 / 1000.)
                            )
                        } else {
                            c.card.by.clone()
                        }
                        .into(),
                        folder: c.folder.is_some(),
                        share: c.share,
                    })
                    .collect();
                ui.set_picker_status(
                    if items.is_empty() {
                        "Ничего не найдено"
                    } else if items.len() >= 512 {
                        "Показана часть списка. Уточните поиск"
                    } else {
                        ""
                    }
                    .into(),
                );
                STATE.with_borrow_mut(|s| s.rows = data);
                ui.set_picker_items(ModelRc::new(VecModel::from(items)));
            });
        });
        STATE.with_borrow_mut(|s| s.task = Some(task));
    });
    let (weak, a) = (ui.as_weak(), app.clone());
    ui.on_picker_send(move |i| {
        let (Some(ui), Some(peer), Some(c)) = (
            weak.upgrade(),
            open_peer(),
            STATE.with_borrow(|s| s.rows.get(i as usize).cloned()),
        ) else {
            return;
        };
        if !c.share || ui.get_friend_chat_editing() {
            return;
        }
        let reply = REPLYING.with_borrow(|r| r.clone());
        match a.send_card(&peer, &ui.get_friend_chat_text(), &c.card, reply.as_deref()) {
            Ok(()) => {
                ui.set_picker_open(false);
                ui.set_friend_chat_text("".into());
                ui.set_friend_chat_replying("".into());
                REPLYING.with_borrow_mut(|r| *r = None);
            }
            Err(e) => ui.set_picker_status(format!("Не отправлено: {e}").into()),
        }
    });
}

pub(super) fn send_link(
    ui: &MainWindow,
    app: &App,
    peer: String,
    text: String,
    reply: Option<String>,
) -> bool {
    let url = text.trim();
    if url.split_whitespace().count() != 1 || !url.starts_with("https://") {
        return false;
    }
    let host = url[8..]
        .split('/')
        .next()
        .unwrap_or("")
        .trim_start_matches("www.");
    if !matches!(
        host,
        "open.spotify.com" | "youtu.be" | "youtube.com" | "music.youtube.com" | "m.youtube.com"
    ) {
        return false;
    }
    let (weak, a) = (ui.as_weak(), app.clone());
    app.runtime().spawn(async move {
        let found = tokio::time::timeout(
            std::time::Duration::from_secs(8),
            a.search_page(text.trim(), SearchSource::Main),
        )
        .await;
        let card = found
            .ok()
            .and_then(Result::ok)
            .filter(|r| r.from_link)
            .and_then(|r| {
                let kind = drx_app::link_page(&text).map(|t| t.0).unwrap_or(
                    if text.contains("/playlist/") {
                        "playlist"
                    } else {
                        "track"
                    },
                );
                results(r)
                    .into_iter()
                    .find(|c| c.share && c.card.kind == kind)
            });
        let result = if let Some(c) = card {
            a.send_card(&peer, "", &c.card, reply.as_deref())
        } else if let Some(id) = reply {
            a.send_chat_reply(&peer, &text, &id)
        } else {
            a.send_chat(&peer, &text)
        };
        if result.is_err() {
            let _ = weak.upgrade_in_event_loop(move |ui| {
                if open_peer().as_ref() == Some(&peer) && ui.get_friend_chat_text().is_empty() {
                    ui.set_friend_chat_text(text.into());
                }
                ui.set_toast("Ссылка не отправлена".into());
            });
        }
    });
    true
}
