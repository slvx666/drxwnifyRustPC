// Release builds have no console window.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! Drxwnify Mini: the native, light edition. All logic lives in `drx-app`; this file only binds the UI to it.

mod artist_view;
mod backup_ui;
mod chat_notify;
mod covers;
mod discord_ui;
mod downloads_ui;
mod friends_view;
mod history_view;
mod home_view;
mod hotkeys;
mod lazy_library;
mod sidebar;
mod lazy_songs;
mod likes_ui;
mod lyrics_ui;
mod nav;
mod os;
mod perf;
mod playlists_ui;
mod portrait_view;
mod queue_ui;
mod rooms_ui;
mod search_view;
mod settings_view;
mod sleep_ui;
mod sound_ui;
mod stats_view;
mod themes;
mod track_menu;
#[cfg(test)]
mod ui_tests;
mod versions_ui;
mod viewer;
mod yt_view;

use drx_app::{App, AppEvent, Command, EditionProfile, LibraryKind, ListSpec};
use drx_core::paths::Profile;
use lazy_songs::LazySongs;
use slint::{ComponentHandle, ModelRc};
use std::rc::Rc;

slint::include_modules!();

/// The native window: no system frame (the top bar is the title bar), but the Windows shadow and, on Windows 11,
/// rounded corners. Developer checks while the owner uses the PC: `DRX_BACKGROUND_AT=x,y` opens the window at that
/// screen position (e.g. on the second monitor) without taking focus.
fn select_backend() {
    let at = std::env::var("DRX_BACKGROUND_AT").ok().and_then(|at| {
        let mut it = at.split(',').filter_map(|v| v.trim().parse::<i32>().ok());
        Some((it.next()?, it.next()?))
    });
    let _ = slint::BackendSelector::new()
        .with_winit_window_attributes_hook(move |a| {
            #[cfg(windows)]
            let a = {
                use slint::winit_030::winit::platform::windows::{
                    CornerPreference, WindowAttributesExtWindows,
                };
                a.with_undecorated_shadow(true)
                    .with_corner_preference(CornerPreference::Round)
            };
            match at {
                Some((x, y)) => a
                    .with_active(false)
                    .with_position(slint::winit_030::winit::dpi::PhysicalPosition::new(x, y)),
                None => a,
            }
        })
        .select();
}

fn main() {
    perf::configure_allocator();
    // `--profile <folder>`: the same as DRX_PROFILE (a drxwnify:// link starts the app without the environment).
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--profile")
        && let Some(p) = args.get(i + 1)
    {
        // SAFETY: the very start of main, before any other thread exists.
        unsafe { std::env::set_var("DRX_PROFILE", p) };
    }
    let resume = backup_ui::Resume::from_args(&args);
    if let Some(resume) = &resume
        && !drx_platform::wait_for_restart(resume.pid)
    {
        return;
    }
    select_backend();
    let profile = match std::env::var_os("DRX_PROFILE") {
        Some(p) => Profile::at(p),
        None => Profile::default_location().expect("no profile folder (APPDATA)"),
    };
    // «Удалить» from Windows «Apps» (the installer's entry runs `drxwnify-mini.exe --uninstall`).
    #[cfg(windows)]
    if args.iter().any(|a| a == "--uninstall") {
        use drx_platform::setup::{APP_NAME, Layout, ask, ask_careful, tell, uninstall};
        let Some(layout) = Layout::current() else {
            return;
        };
        // `--quiet`: no questions, the profile stays (scripted removal, checks).
        if args.iter().any(|a| a == "--quiet") {
            uninstall(&layout, None);
            return;
        }
        if !ask(
            APP_NAME,
            &format!(
                "Удалить {APP_NAME} с этого компьютера?

Закройте программу, если она открыта."
            ),
        ) {
            return;
        }
        let data = ask_careful(
            APP_NAME,
            &format!(
                "Удалить и ваши данные — медиатеку, настройки, историю и чаты?

{}

«Нет» — данные останутся, и при новой установке всё будет на месте.",
                profile.root().display()
            ),
        );
        uninstall(&layout, data.then(|| profile.root()));
        tell(APP_NAME, &format!("{APP_NAME} удалён."));
        return;
    }
    // One instance per profile: a second launch brings the running window up and quits.
    let guard = match drx_platform::single_instance(
        &os::instance_name(profile.root()),
        &os::launch_argument(),
    ) {
        drx_platform::Instance::First(g) => g,
        drx_platform::Instance::Second => return,
    };
    let restored = resume.map(|resume| resume.apply(&profile));
    // Keep only the crash location, never account data or panic payloads.
    let crash = profile.root().join("mini-panic.log");
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(loc) = info.location() {
            let _ = std::fs::write(&crash, format!("{:?} {loc}", std::time::SystemTime::now()));
        }
        previous(info);
    }));
    let app = App::start(profile, EditionProfile::mini()).expect("start core");
    // Developer shortcut: `--import <backup>` imports before the window opens.
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--import")
        && let Some(path) = args.get(i + 1)
    {
        let cmd = Command::ImportBackup {
            path: path.into(),
            keep_youtube_session: false,
        };
        if let Err(e) = app.runtime().block_on(app.run(cmd)) {
            eprintln!("import failed: {e}");
        }
    }
    perf::init();
    perf::set_profile(app.profile().root());
    // Quality and the content language/country of YouTube (keys shared with the phone).
    app.apply_content_prefs(drx_platform::user_locale());
    let ui = MainWindow::new().expect("create window");

    // Developer check of other themes: `DRX_THEME=<id>` or `DRX_THEME=<id>:day`.
    let (theme, day) = match std::env::var("DRX_THEME") {
        Ok(v) => (v.trim_end_matches(":day").to_string(), v.ends_with(":day")),
        Err(_) => (themes::current_theme_id(&app), themes::current_day(&app)),
    };
    themes::apply(&ui, &theme, day);
    // DRX_ANIM_MS: stretch the opening animations (checks of a frame in the middle of one).
    if let Some(ms) = std::env::var("DRX_ANIM_MS")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
    {
        ui.global::<Anim>().set_page(ms);
    }
    ui.set_day_theme(day);

    let songs = Rc::new(LazySongs::new(app.clone(), ListSpec::LikedSongs));
    ui.set_songs(ModelRc::from(songs.clone()));
    nav::init(&songs);
    nav::set_ui(&ui, &app);
    sidebar::bind(&ui, &app);
    {
        let (weak, worker) = (ui.as_weak(), app.clone());
        ui.on_pin_library(move |key| {
            let Some(ui) = weak.upgrade() else { return };
            match library_model(&ui, &worker).toggle_pin(key.to_string()) {
                Ok(()) => ui.invoke_library_panel_changed(),
                Err(_) => ui.set_toast("Не удалось сохранить закрепления".into()),
            }
        });
    }
    refresh_library(&ui, &app, &songs);
    ui.set_view_subtitle(format!("{} треков", songs.len()).into());

    {
        let (app2, ui_w, songs2) = (app.clone(), ui.as_weak(), songs.clone());
        ui.on_open_library(move |item| {
            let Some(ui) = ui_w.upgrade() else { return };
            let spec = match item.kind.as_str() {
                "playlist" => ListSpec::Playlist {
                    id: item.id.to_string(),
                },
                "liked" => ListSpec::LikedSongs,
                "top" => ListSpec::Top {
                    period: app2.top_period(),
                    size: app2.top_size(),
                },
                "album" => ListSpec::Album {
                    id: item.id.to_string(),
                },
                "artist" => ListSpec::Artist {
                    id: item.id.to_string(),
                },
                "remote" => match ListSpec::from_entry_id(item.id.as_str()) {
                    Some(spec) => spec,
                    None => match item.id.as_str() {
                        id if id.starts_with("yt:list:") => ListSpec::YtList {
                            id: id.trim_start_matches("yt:list:").to_owned(),
                        },
                        id if id.starts_with("yt:ch:") => {
                            nav::go(
                                &ui,
                                &app2,
                                &songs2,
                                nav::Page::yt(
                                    id.trim_start_matches("yt:ch:"),
                                    None,
                                    &item.title,
                                ),
                            );
                            return;
                        }
                        id if id.starts_with("ym_") => {
                            open_music_page(
                                &ui,
                                &app2,
                                id.to_owned(),
                                false,
                                item.title.to_string(),
                                item.thumb.to_string(),
                            );
                            return;
                        }
                        _ => return,
                    },
                },
                _ => return,
            };
            let page = nav::Page::list(
                spec,
                &item.title,
                &item.id,
                Some(item.thumb.to_string()).filter(|t| !t.is_empty()),
            );
            nav::go(&ui, &app2, &songs2, page);
        });
    }
    // Artist and album links (rows, now playing, player bar): the database page when the library has it,
    // otherwise the catalog page.
    {
        let (app2, ui_w, songs2) = (app.clone(), ui.as_weak(), songs.clone());
        ui.on_open_artist(move |id| {
            let Some(ui) = ui_w.upgrade() else { return };
            if id.is_empty() {
                return;
            }
            // A YouTube artist or channel (UC…) opens its YouTube page.
            if id.starts_with("UC") {
                nav::go(&ui, &app2, &songs2, nav::Page::yt(&id, None, ""));
                return;
            }
            open_music_page(
                &ui,
                &app2,
                id.to_string(),
                true,
                String::new(),
                String::new(),
            );
        });
        let (app2, ui_w, songs2) = (app.clone(), ui.as_weak(), songs.clone());
        ui.on_open_album(move |id| {
            let Some(ui) = ui_w.upgrade() else { return };
            if id.is_empty() {
                return;
            }
            // A YouTube Music album (MPREb…) opens as a YouTube list.
            let spec = if id.starts_with("MPRE") {
                ListSpec::YtList { id: id.to_string() }
            } else {
                open_music_page(
                    &ui,
                    &app2,
                    id.to_string(),
                    false,
                    String::new(),
                    String::new(),
                );
                return;
            };
            let page = nav::Page::list(spec, "", "", None);
            nav::go(&ui, &app2, &songs2, page);
        });
        let (app2, ui_w, songs2) = (app.clone(), ui.as_weak(), songs.clone());
        ui.on_back(move || {
            if let Some(ui) = ui_w.upgrade() {
                nav::step(&ui, &app2, &songs2, -1);
            }
        });
        let (app2, ui_w, songs2) = (app.clone(), ui.as_weak(), songs.clone());
        ui.on_forward(move || {
            if let Some(ui) = ui_w.upgrade() {
                nav::step(&ui, &app2, &songs2, 1);
            }
        });
        {
            let ui_w = ui.as_weak();
            i_slint_backend_winit::drx_hooks::set_mouse_back(move || {
                let ui_w = ui_w.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w.upgrade() {
                        ui.invoke_back();
                    }
                });
            });
            let ui_w = ui.as_weak();
            i_slint_backend_winit::drx_hooks::set_mouse_forward(move || {
                let ui_w = ui_w.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w.upgrade() {
                        ui.invoke_forward();
                    }
                });
            });
        }
        let (app2, ui_w, songs2) = (app.clone(), ui.as_weak(), songs.clone());
        ui.on_home(move || {
            if let Some(ui) = ui_w.upgrade() {
                nav::go(&ui, &app2, &songs2, nav::Page::home());
            }
        });
    }
    // Settings: every change is saved at once and applied without a restart.
    {
        let (app2, ui_w, songs2) = (app.clone(), ui.as_weak(), songs.clone());
        ui.on_open_settings(move || {
            if let Some(ui) = ui_w.upgrade() {
                nav::go(&ui, &app2, &songs2, nav::Page::settings());
            }
        });
        let accounts_changed = {
            let (app2, ui_w, songs2) = (app.clone(), ui.as_weak(), songs.clone());
            Rc::new(move || {
                let Some(ui) = ui_w.upgrade() else { return };
                settings_view::fill(&ui, &app2);
                refresh_library(&ui, &app2, &songs2);
                if nav::current().is_some_and(|p| p.kind == nav::PageKind::List && matches!(p.spec, ListSpec::LikedSongs | ListSpec::VkMyMusic | ListSpec::SpotifyLiked | ListSpec::YandexLiked)) {
                    let spec = app2.primary_likes();
                    let id = spec.entry_id().unwrap_or_else(|| "liked".into());
                    nav::go_page(&ui, &app2, nav::Page::list(spec, "Любимые треки", &id, None));
                }
                let a = app2.clone();
                app2.runtime().spawn(async move {
                    let _ = a.refresh_remote_library().await;
                });
            })
        };
        let (app2, ui_w, changed) = (app.clone(), ui.as_weak(), accounts_changed.clone());
        ui.on_set_main_account(move |k| {
            if let Some(s) = settings_view::source_of(&k) {
                match app2.set_main_account(s) {
                    Ok(()) => changed(),
                    Err(e) => {
                        if let Some(ui) = ui_w.upgrade() {
                            ui.set_toast(format!("Не удалось сохранить: {e}").into());
                        }
                    }
                }
            }
        });
        let (app2, changed) = (app.clone(), accounts_changed);
        ui.on_set_account_tab(move |k, on| {
            if let Some(s) = settings_view::source_of(&k)
                && app2.set_account_tab(s, on).is_ok()
            {
                changed();
            }
        });
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        ui.on_set_theme(move |id| {
            let Some(ui) = ui_w.upgrade() else { return };
            let _ = app2.set_pref(
                themes::THEME_KEY,
                drx_core::prefs::PrefValue::String(id.to_string()),
            );
            settings_view::apply_theme(&ui, &app2);
            settings_view::fill(&ui, &app2);
        });
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        ui.on_set_day(move |day| {
            let Some(ui) = ui_w.upgrade() else { return };
            let _ = app2.set_pref(themes::DAY_KEY, drx_core::prefs::PrefValue::Bool(day));
            settings_view::apply_theme(&ui, &app2);
            if ui.get_view_settings() {
                settings_view::fill(&ui, &app2);
            }
        });
    }
    {
        let (ui_w, songs2) = (ui.as_weak(), songs.clone());
        ui.on_artist_more(move || {
            if let Some(ui) = ui_w.upgrade() {
                artist_view::toggle_more(&ui, &songs2);
            }
        });
    }
    {
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        ui.on_artist_load_discography(move || {
            if let Some(ui) = ui_w.upgrade() {
                artist_view::load_discography(&ui, &app2);
            }
        });
    }
    {
        let app2 = app.clone();
        ui.on_artist_play_album(move |album_id| {
            artist_view::play_album(&app2, &album_id);
        });
    }
    {
        let app2 = app.clone();
        ui.on_artist_play_track(move |track_id| {
            artist_view::play_track(&app2, &track_id);
        });
    }
    {
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        ui.on_artist_toggle_album_save(move |album_id| {
            if let Some(ui) = ui_w.upgrade() {
                artist_view::toggle_album_save(&ui, &app2, &album_id);
            }
        });
    }
    {
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        ui.on_artist_share_album(move |album_id| {
            if let Some(ui) = ui_w.upgrade() {
                artist_view::share_album(&ui, &app2, &album_id);
            }
        });
    }
    {
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        ui.on_artist_download_discography_album(move |album_id| {
            if let Some(ui) = ui_w.upgrade() {
                artist_view::download_album(&ui, &app2, &album_id);
            }
        });
    }
    {
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        ui.on_download_page(move || {
            if let Some(ui) = ui_w.upgrade() {
                nav::download_current_page(&ui, &app2);
            }
        });
    }
    // History and statistics.
    {
        let (app2, ui_w, songs2) = (app.clone(), ui.as_weak(), songs.clone());
        ui.on_open_history(move || {
            if let Some(ui) = ui_w.upgrade() {
                nav::go(&ui, &app2, &songs2, nav::Page::history());
            }
        });
        let (app2, ui_w, songs2) = (app.clone(), ui.as_weak(), songs.clone());
        ui.on_open_stats(move || {
            if let Some(ui) = ui_w.upgrade() {
                nav::go(&ui, &app2, &songs2, nav::Page::stats());
            }
        });
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        ui.on_history_play(move |i| {
            if let Some(id) = history_view::play(&app2, i.max(0) as usize)
                && let Some(ui) = ui_w.upgrade()
            {
                ui.set_now_id(id.into());
            }
        });
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        ui.on_history_remove(move |e| {
            if let Some(ui) = ui_w.upgrade() {
                history_view::remove(&ui, &app2, e as i64);
            }
        });
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        ui.on_stats_period(move |i| {
            if let Some(ui) = ui_w.upgrade() {
                stats_view::set_period(&ui, &app2, i.max(0) as usize);
            }
        });
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        ui.on_stats_play(move |i| {
            if let Some(id) = stats_view::play(&app2, i.max(0) as usize)
                && let Some(ui) = ui_w.upgrade()
            {
                ui.set_now_id(id.into());
            }
        });
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        ui.on_stats_more(move || {
            if let Some(ui) = ui_w.upgrade() {
                stats_view::toggle_more(&ui, &app2);
            }
        });
    }
    // Search: suggestions, history, results.
    {
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        ui.on_search_typing(move |t| {
            if let Some(ui) = ui_w.upgrade() {
                search_view::typing(&ui, &app2, t.to_string());
            }
        });
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        ui.on_forget_search(move |q| {
            let (app3, ui_w2, q) = (app2.clone(), ui_w.clone(), q.to_string());
            app2.runtime().spawn(async move {
                let _ = app3.forget_search(&q).await;
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_w2.upgrade() {
                        let text = ui.get_search_text().to_string();
                        search_view::typing(&ui, &app3, text);
                    }
                });
            });
        });
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        ui.on_clear_search_history(move || {
            let app3 = app2.clone();
            app2.runtime().spawn(async move {
                let _ = app3.clear_search_history().await;
            });
            if let Some(ui) = ui_w.upgrade() {
                search_view::close_suggestions(&ui);
            }
        });
        let (app2, ui_w, songs2) = (app.clone(), ui.as_weak(), songs.clone());
        ui.on_search_source(move |i| {
            let Some(ui) = ui_w.upgrade() else { return };
            if let (Some(src), Some((q, _))) = (
                search_view::source_at(i.max(0) as usize),
                search_view::current(),
            ) {
                nav::go(&ui, &app2, &songs2, nav::Page::search(&q, src));
            }
        });
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        ui.on_search_retry(move || {
            if let Some(ui) = ui_w.upgrade()
                && let Some((query, source)) = search_view::current()
            {
                search_view::show(&ui, &app2, &query, source);
            }
        });
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        ui.on_search_play(move |i| {
            if let Some(id) = search_view::play(&app2, i.max(0) as usize)
                && let Some(ui) = ui_w.upgrade()
            {
                ui.set_now_id(id.into());
            }
        });
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        ui.on_search_top(move || {
            let Some(ui) = ui_w.upgrade() else { return };
            match search_view::top(&ui) {
                Some(search_view::Top::Artist(id)) => ui.invoke_open_artist(id.into()),
                Some(search_view::Top::Track) => {
                    if let Some(id) = search_view::play(&app2, 0) {
                        ui.set_now_id(id.into());
                    }
                }
                None => {}
            }
        });
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        ui.on_search_more(move || {
            if let Some(ui) = ui_w.upgrade() {
                search_view::toggle_expanded(&ui, &app2);
            }
        });
        let ui_w = ui.as_weak();
        ui.on_search_artist(move |i| {
            if let (Some(ui), Some(id)) =
                (ui_w.upgrade(), search_view::artist_id(i.max(0) as usize))
            {
                ui.invoke_open_artist(id.into());
            }
        });
        let ui_w = ui.as_weak();
        ui.on_search_album(move |i| {
            if let (Some(ui), Some(id)) = (ui_w.upgrade(), search_view::album_id(i.max(0) as usize))
            {
                ui.invoke_open_album(id.into());
            }
        });
        let (app2, ui_w, songs2) = (app.clone(), ui.as_weak(), songs.clone());
        ui.on_search_playlist(move |i| {
            let Some(ui) = ui_w.upgrade() else { return };
            let Some((id, title, image, library)) = search_view::playlist(i.max(0) as usize) else {
                return;
            };
            let page = nav::Page::list(app2.playlist_page(&id, library), &title, "", image);
            nav::go(&ui, &app2, &songs2, page);
        });
    }
    // Page heading buttons and the player's shuffle / repeat.
    {
        let (app2, ui_w, songs2) = (app.clone(), ui.as_weak(), songs.clone());
        ui.on_play_all(move || {
            let Some(ui) = ui_w.upgrade() else { return };
            if let Some(r) = songs2.row(0) {
                ui.set_now_id(r.id.into());
            }
            let (app3, h) = (app2.clone(), songs2.handle());
            app2.runtime().spawn(async move {
                let _ = app3.play_list(h, 0).await;
            });
        });
        let (app2, songs2) = (app.clone(), songs.clone());
        ui.on_shuffle_all(move || {
            let (app3, h) = (app2.clone(), songs2.handle());
            app2.runtime().spawn(async move {
                let _ = app3.play_list_shuffled(h).await;
            });
        });
        let app2 = app.clone();
        ui.on_toggle_shuffle(move || {
            let on = app2.now_playing().borrow().shuffle;
            app2.set_shuffle(!on);
        });
        let app2 = app.clone();
        ui.on_cycle_repeat(move || {
            let r = app2.now_playing().borrow().repeat;
            app2.set_repeat(r.next());
        });
        ui.set_now_shuffle(app.now_playing().borrow().shuffle);
        ui.set_now_repeat(app.now_playing().borrow().repeat as i32);
    }
    // Library panel: chips, order, search (LibraryMixScreen).
    {
        use drx_app::{LibraryGroup, MixSort};
        let (app2, ui_w, songs2) = (app.clone(), ui.as_weak(), songs.clone());
        ui.on_lib_set_filter(move |f| {
            let Some(ui) = ui_w.upgrade() else { return };
            change_library_view(&ui, &app2, &songs2, |v| {
                v.filter = match f.as_str() {
                    "playlists" => Some(LibraryGroup::Playlists),
                    "albums" => Some(LibraryGroup::Albums),
                    "artists" => Some(LibraryGroup::Artists),
                    _ => None,
                }
            });
        });
        let (app2, ui_w, songs2) = (app.clone(), ui.as_weak(), songs.clone());
        ui.on_lib_set_sort(move |s| {
            let Some(ui) = ui_w.upgrade() else { return };
            change_library_view(&ui, &app2, &songs2, |v| {
                v.sort = match s.as_str() {
                    "name" => MixSort::Name,
                    "updated" => MixSort::Updated,
                    _ => MixSort::Added,
                };
                // Names read А→Я by default, dates newest first.
                v.descending = v.sort != MixSort::Name;
            });
        });
        let (app2, ui_w, songs2) = (app.clone(), ui.as_weak(), songs.clone());
        ui.on_lib_set_descending(move |d| {
            let Some(ui) = ui_w.upgrade() else { return };
            change_library_view(&ui, &app2, &songs2, |v| v.descending = d);
        });
        let (app2, ui_w, songs2) = (app.clone(), ui.as_weak(), songs.clone());
        ui.on_lib_query(move |q| {
            let Some(ui) = ui_w.upgrade() else { return };
            change_library_view(&ui, &app2, &songs2, |v| v.query = q.to_string());
        });
    }
    {
        let app2 = app.clone();
        ui.on_home_play(move |sec, card| {
            home_view::play(&app2, sec.max(0) as usize, card.max(0) as usize)
        });
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        ui.on_home_random(move || {
            if !home_view::play_random(&app2)
                && let Some(ui) = ui_w.upgrade()
            {
                ui.set_toast("Главная ещё загружается".into());
            }
        });
    }
    {
        let (app2, ui_w, songs2) = (app.clone(), ui.as_weak(), songs.clone());
        ui.on_play(move |i| {
            let Some(ui) = ui_w.upgrade() else { return };
            ui.set_current_index(i);
            if let Some(r) = songs2.row(i.max(0) as usize) {
                ui.set_now_id(r.id.into());
            }
            let (app3, h) = (app2.clone(), songs2.handle());
            app2.runtime().spawn(async move {
                let _ = app3.play_list(h, i.max(0) as usize).await;
            });
        });
    }
    backup_ui::wire(&ui, &app);
    {
        let (app2, ui_w, songs2) = (app.clone(), ui.as_weak(), songs.clone());
        ui.on_search(move |q| {
            let Some(ui) = ui_w.upgrade() else { return };
            let q = q.trim().to_string();
            if q.is_empty() {
                return;
            }
            // Keep an explicitly selected source for this session.
            let source = search_view::current()
                .map(|(_, s)| s)
                .unwrap_or(drx_app::SearchSource::All);
            nav::go(&ui, &app2, &songs2, nav::Page::search(&q, source));
        });
    }
    let seek_hold = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(0));
    {
        let a = app.clone();
        ui.on_toggle(move || a.toggle_play());
        let a = app.clone();
        ui.on_next(move || a.next_track());
        let a = app.clone();
        ui.on_prev(move || a.previous_track());
        let a = app.clone();
        let ui_w = ui.as_weak();
        let seek_hold2 = seek_hold.clone();
        ui.on_seek(move |f| {
            let Some(ui) = ui_w.upgrade() else { return };
            // Not started yet (restored after launch): the track's own length; it starts there when played.
            let d = a.clock().duration_s.or_else(|| {
                let d = ui.get_duration_s() as f64;
                (d > 0.0).then_some(d)
            });
            if let Some(d) = d {
                let s = d * f as f64;
                a.seek(s);
                // The bar stays where it was let go (also paused, when no timer moves it).
                ui.set_position(fmt_time(s).into());
                ui.set_progress(f);
                // Suppress tick updates for 600ms to avoid rubber-banding.
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as i64;
                seek_hold2.store(now_ms, std::sync::atomic::Ordering::Relaxed);
            }
        });
        let a = app.clone();
        ui.on_volume_changed(move |v| a.set_volume(v));
    }

    // Side column widths the owner dragged (PC-only keys; the phone ignores them).
    {
        let grid = ui.global::<Grid>();
        if let Some(w) = app
            .pref_i64("pcLibraryWidth")
            .filter(|w| (200..=480).contains(w))
        {
            grid.set_lib_width(w as f32);
        }
        if let Some(w) = app
            .pref_i64("pcSideWidth")
            .filter(|w| (240..=520).contains(w))
        {
            grid.set_side_width(w as f32);
        }
        let (a, ui_w) = (app.clone(), ui.as_weak());
        ui.on_panels_resized(move || {
            let Some(ui) = ui_w.upgrade() else { return };
            let grid = ui.global::<Grid>();
            let _ = a.set_pref(
                "pcLibraryWidth",
                drx_core::prefs::PrefValue::Int(grid.get_lib_width().round() as i32),
            );
            let _ = a.set_pref(
                "pcSideWidth",
                drx_core::prefs::PrefValue::Int(grid.get_side_width().round() as i32),
            );
        });
    }

    // A toast stays 4 s after its last change (a newer one starts its own 4 s).
    {
        let ui_w = ui.as_weak();
        let seq = Rc::new(std::cell::Cell::new(0u64));
        ui.on_toast_shown(move |_| {
            let n = seq.get() + 1;
            seq.set(n);
            let (ui_w, seq) = (ui_w.clone(), seq.clone());
            slint::Timer::single_shot(std::time::Duration::from_secs(4), move || {
                if seq.get() == n
                    && let Some(ui) = ui_w.upgrade()
                {
                    ui.set_toast("".into());
                }
            });
        });
    }

    // Now playing → UI. The progress timer runs only while something plays (Mini: no redraws when idle).
    let progress = Rc::new(slint::Timer::default());
    {
        let mut rx = app.now_playing();
        let ui_w = ui.as_weak();
        let app_now0 = app.clone();
        app.runtime().spawn(async move {
            let mut last_recent_track: Option<String> = None;
            while rx.changed().await.is_ok() {
                let now = rx.borrow().clone();
                if now.playing
                    && let Some(t) = &now.track
                    && last_recent_track.as_deref() != Some(t.id.as_str())
                {
                    last_recent_track = Some(t.id.clone());
                    app_now0.record_played_track(t);
                }
                let ui_w = ui_w.clone();
                let app_now = app_now0.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = ui_w.upgrade() else { return };
                    if let Some(t) = &now.track {
                        ui.set_now_title(t.title.clone().into());
                        if ui.get_now_id() != t.id.as_str() {
                            ui.set_now_id(t.id.clone().into());
                        }
                        // A click can already have updated now-id. The heart tracks its own revision.
                        likes_ui::sync_current(&ui, &app_now);
                        ui.set_now_artists(t.artist_names().into());
                        sidebar::track(&ui, &app_now, t);
                        ui.set_now_artist_id(
                            t.artists
                                .first()
                                .map(|a| a.id.clone())
                                .unwrap_or_default()
                                .into(),
                        );
                        ui.set_now_album_id(
                            t.album
                                .as_ref()
                                .map(|a| a.id.clone())
                                .unwrap_or_default()
                                .into(),
                        );
                        ui.set_now_info(
                            t.album
                                .as_ref()
                                .map(|a| a.name.clone())
                                .unwrap_or_default()
                                .into(),
                        );
                        ui.set_duration(fmt_time(t.duration_ms as f64 / 1000.0).into());
                        ui.set_duration_s(t.duration_ms as f32 / 1000.0);
                        let url = t
                            .album
                            .as_ref()
                            .and_then(|a| drx_catalog::model::best_image(&a.images, 600))
                            .map(|i| i.url.clone());
                        ui.set_now_cover_url(url.unwrap_or_default().into());
                        ui.invoke_images_changed();
                    }
                    if let Some(i) = now.index {
                        ui.set_current_index(i as i32);
                    }
                    let up: Vec<QueueItem> = now
                        .upcoming
                        .iter()
                        .take(3)
                        .map(|t| QueueItem {
                            id: t.id.clone().into(),
                            artist_id: t
                                .artists
                                .first()
                                .map(|a| a.id.clone())
                                .unwrap_or_default()
                                .into(),
                            title: t.title.clone().into(),
                            artists: t.artist_names().into(),
                        })
                        .collect();
                    ui.set_upcoming(ModelRc::new(slint::VecModel::from(up)));
                    LYRICS.with(|l| *l.borrow_mut() = now.lyrics.clone());
                    match now.lyrics.as_deref() {
                        Some(drx_lyrics::Lyrics::Plain(text)) => {
                            ui.set_has_lyrics(true);
                            ui.set_lyric_now(
                                text.lines()
                                    .take(3)
                                    .collect::<Vec<_>>()
                                    .join(
                                        "
",
                                    )
                                    .into(),
                            );
                            ui.set_lyric_next("".into());
                        }
                        Some(drx_lyrics::Lyrics::Synced(_)) => ui.set_has_lyrics(true),
                        None => ui.set_has_lyrics(false),
                    }
                    ui.set_playing(now.playing);
                    ui.set_now_shuffle(now.shuffle);
                    ui.set_now_repeat(now.repeat as i32);
                    if let Some(e) = &now.error {
                        let message = format!("Не удалось включить: {e}");
                        if ui.get_playback_error_toast().as_str() != message {
                            ui.set_playback_error_toast(message.clone().into());
                            ui.set_toast(message.into());
                        }
                    } else if !ui.get_playback_error_toast().is_empty() {
                        if ui.get_toast() == ui.get_playback_error_toast() {
                            ui.set_toast("".into());
                        }
                        ui.set_playback_error_toast("".into());
                    }
                    ui.invoke_playing_changed();
                });
            }
        });
        let (a, ui_w) = (app.clone(), ui.as_weak());
        let timer = progress.clone();
        let seek_hold_timer = seek_hold.clone();
        ui.on_playing_changed(move || {
            let Some(ui) = ui_w.upgrade() else { return };
            if ui.get_playing() {
                let (a, ui_w, seek_hold) = (a.clone(), ui_w.clone(), seek_hold_timer.clone());
                timer.start(
                    slint::TimerMode::Repeated,
                    std::time::Duration::from_millis(500),
                    move || {
                        let Some(ui) = ui_w.upgrade() else { return };
                        let now_ms = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis() as i64;
                        let held_ms = seek_hold.load(std::sync::atomic::Ordering::Relaxed);
                        if held_ms > 0 && now_ms - held_ms < 600 {
                            // Skip updating the progress bar — still in seek hold period.
                        } else {
                            if held_ms > 0 {
                                seek_hold.store(0, std::sync::atomic::Ordering::Relaxed);
                            }
                            let c = a.clock();
                            ui.set_position(fmt_time(c.position_s).into());
                            if let Some(d) = c.duration_s.filter(|d| *d > 0.0) {
                                ui.set_duration(fmt_time(d).into());
                                ui.set_duration_s(d as f32);
                                ui.set_progress((c.position_s / d).clamp(0.0, 1.0) as f32);
                            }
                        }
                    },
                );
            } else {
                timer.stop();
                // Paused (or a restored track not started yet): the bar and its hover time still know the length.
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as i64;
                let held_ms = seek_hold_timer.load(std::sync::atomic::Ordering::Relaxed);
                if held_ms > 0 && now_ms - held_ms < 600 {
                    // Skip updating progress bar when paused if in seek hold period.
                } else {
                    if held_ms > 0 {
                        seek_hold_timer.store(0, std::sync::atomic::Ordering::Relaxed);
                    }
                    let c = a.clock();
                    ui.set_position(fmt_time(c.position_s).into());
                    if let Some(d) = c.duration_s.filter(|d| *d > 0.0) {
                        ui.set_duration(fmt_time(d).into());
                        ui.set_duration_s(d as f32);
                        ui.set_progress((c.position_s / d).clamp(0.0, 1.0) as f32);
                    }
                }
            }
        });
    }
    {
        let (app2, songs2) = (app.clone(), songs.clone());
        let ui_w = ui.as_weak();
        let _ = (app2, ui_w);
        // The heading and the artist's tracks follow when the new count comes (nav::list_loaded).
        ui.on_list_changed(move || songs2.invalidate());
    }
    {
        let (app2, ui_w, songs2) = (app.clone(), ui.as_weak(), songs.clone());
        ui.on_library_changed(move || {
            let Some(ui) = ui_w.upgrade() else { return };
            let spec = app2.primary_likes();
            let id = spec.entry_id().unwrap_or_else(|| "liked".into());
            nav::go_page(&ui, &app2, nav::Page::list(spec, "Любимые треки", &id, None));
            refresh_library(&ui, &app2, &songs2);
        });
    }

    {
        let (app2, ui_w, songs2) = (app.clone(), ui.as_weak(), songs.clone());
        ui.on_library_panel_changed(move || {
            if let Some(ui) = ui_w.upgrade() {
                refresh_library(&ui, &app2, &songs2);
            }
        });
    }
    {
        let (app2, ui_w, songs2) = (app.clone(), ui.as_weak(), songs.clone());
        let pending = Rc::new(std::cell::Cell::new(false));
        ui.on_images_changed(move || {
            // Many covers arrive together: redraw once per 150 ms.
            if pending.replace(true) {
                return;
            }
            let (app3, ui_w2, songs3, pending2) =
                (app2.clone(), ui_w.clone(), songs2.clone(), pending.clone());
            slint::Timer::single_shot(std::time::Duration::from_millis(150), move || {
                pending2.set(false);
                let Some(ui) = ui_w2.upgrade() else { return };
                sidebar::image(&ui, &app3);
                songs3.refresh_covers();
                library_model(&ui, &app3).refresh_covers();
                if ui.get_view_friends() {
                    friends_view::refresh(&ui, &app3);
                }
                let url = ui.get_now_cover_url().to_string();
                if url.is_empty() {
                    ui.set_has_now_cover(false);
                } else if let Some(c) =
                    cover_r(&app3, &url, NOW_COVER, theme_r(100.0, NOW_COVER, 288.0))
                {
                    ui.set_now_cover(c);
                    ui.set_has_now_cover(true);
                    if let Some(small) = cover_r(&app3, &url, 104, theme_r(ROW_COVER_R, 104, 52.0))
                    {
                        ui.set_now_cover_small(small);
                    }
                }
                nav::refresh_releases(&ui, &app3);
                home_view::refresh(&ui, &app3);
                search_view::refresh_covers(&ui, &app3);
                artist_view::refresh_covers(&ui, &app3, &songs3);
                history_view::refresh_covers(&ui);
                yt_view::refresh_covers(&ui, &app3);
                stats_view::refresh_covers(&ui, &app3);
                viewer::refresh(&ui, &app3);
                queue_ui::refresh_covers(&ui, &app3);
                friends_view::refresh_send_dialog(&ui, &app3);
                let url = ui.get_view_cover_url().to_string();
                if !url.is_empty()
                    && let Some(c) = cover_r(
                        &app3,
                        &url,
                        HEADER_COVER,
                        theme_r(100.0, HEADER_COVER, 132.0),
                    )
                {
                    ui.set_view_cover(c);
                    ui.set_has_view_cover(true);
                }
            });
        });
    }
    // The accounts' playlists load in the background and appear in the library panel when ready.
    {
        let a = app.clone();
        app.runtime().spawn(async move {
            let _ = a.refresh_remote_library().await;
        });
    }

    // Core events → UI thread. Lists refresh only when their tables change; nothing polls.
    {
        let mut rx = app.events();
        let ui_w = ui.as_weak();
        app.runtime().spawn(async move {
            while let Ok(ev) = rx.recv().await {
                let ui_w = ui_w.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = ui_w.upgrade() else { return };
                    match ev {
                        AppEvent::ListChanged { .. } | AppEvent::LibraryReplaced => {
                            ui.invoke_list_changed()
                        }
                        AppEvent::LibraryChanged => ui.invoke_library_panel_changed(),
                        AppEvent::ImageReady { .. } => ui.invoke_images_changed(),
                        AppEvent::Notice(text) => ui.set_toast(text.into()),
                    }
                });
            }
        });
    }

    // Developer check without clicking (no automation needed): DRX_DEMO=<library id> opens that list and plays
    // the first track at volume 0 (`vk` = VK «Моя музыка», `album`/`artist` = the first saved one). Not a user feature.
    // Developer checks with real clicks stay silent: DRX_MUTE=1.
    if std::env::var("DRX_MUTE").is_ok() {
        app.set_volume(0.0);
    }
    if std::env::var("DRX_DEMO").is_err() {
        nav::go(&ui, &app, &songs, nav::Page::home());
        // The last run's queue, paused where it was (Android PersistentQueue).
        app.restore_queue();
    }
    home_view::wire(&ui, &app);
    home_view::follow_friends(&ui, &app);
    ui.set_friends_available(app.friends().is_some());
    app.keep_queue_saved();
    let demo_page = std::env::var("DRX_DEMO").ok();
    // DRX_DEMO=settings[:<px>]: the settings page, scrolled that far (checks by screenshot, no input).
    if let Some(rest) = demo_page
        .as_deref()
        .and_then(|d| d.strip_prefix("settings"))
    {
        nav::go(&ui, &app, &songs, nav::Page::settings());
        let y: f32 = rest.trim_start_matches(':').parse().unwrap_or(0.0);
        ui.global::<SettingsUi>().set_start_y(y);
    } else if demo_page.as_deref() == Some("top") {
        let spec = ListSpec::Top {
            period: app.top_period(),
            size: app.top_size(),
        };
        nav::go(
            &ui,
            &app,
            &songs,
            nav::Page::list(spec, &format!("Мой топ {}", app.top_size()), "top", None),
        );
    } else if demo_page.as_deref() == Some("wrapped") {
        nav::go(&ui, &app, &songs, nav::Page::stats());
        stats_view::set_period(&ui, &app, drx_app::StatPeriod::ALL.len() - 1);
    } else if demo_page.as_deref() == Some("history") {
        nav::go(&ui, &app, &songs, nav::Page::history());
    } else if demo_page.as_deref() == Some("stats") {
        nav::go(&ui, &app, &songs, nav::Page::stats());
    } else if let Some(y) = std::env::var("DRX_DEMO")
        .ok()
        .and_then(|d| d.strip_prefix("yt:").map(str::to_string))
    {
        // DRX_DEMO=yt:moods|new, yt:<browse id> (a page), yt:list:<id> (a playlist or album).
        let page = match y.as_str() {
            "moods" | "new" => yt_view::root_page(&y),
            _ => match y.strip_prefix("list:") {
                Some(id) => nav::Page::list(ListSpec::YtList { id: id.to_string() }, "", "", None),
                None => nav::Page::yt(&y, None, ""),
            },
        };
        nav::go(&ui, &app, &songs, page);
    } else if let Some(q) = std::env::var("DRX_DEMO")
        .ok()
        .and_then(|d| d.strip_prefix("search:").map(str::to_string))
    {
        nav::go(
            &ui,
            &app,
            &songs,
            nav::Page::search(&q, drx_app::SearchSource::All),
        );
    } else if let Some(demo) = std::env::var("DRX_DEMO")
        .ok()
        .filter(|d| !d.starts_with("chat") && d != "top" && d != "wrapped")
    {
        app.set_volume(0.0);
        let entries = app
            .runtime()
            .block_on(app.library_entries())
            .unwrap_or_default();
        let found = match demo.as_str() {
            "vk" => entries.iter().find(|e| e.id == "vk:liked"),
            "album" => entries.iter().find(|e| e.kind == LibraryKind::Album),
            "artist" => entries.iter().find(|e| e.kind == LibraryKind::Artist),
            id => entries.iter().find(|e| e.id == id),
        };
        // The list's own title and subtitle, so screenshots look real.
        let item = match found {
            Some(e) => LibItem {
                pinned: false,
                pin_key: Default::default(),
                artwork_kind: Default::default(),
                title: e.title.clone().into(),
                subtitle: e.subtitle.clone().into(),
                kind: lazy_library::kind_name(e.kind).into(),
                id: e.id.clone().into(),
                cover: Default::default(),
                has_cover: false,
                thumb: e.thumbnail.clone().unwrap_or_default().into(),
                downloaded: false,
            },
            None => LibItem {
                pinned: false,
                pin_key: Default::default(),
                artwork_kind: Default::default(),
                title: demo.clone().into(),
                subtitle: "".into(),
                kind: "remote".into(),
                id: demo.into(),
                cover: Default::default(),
                has_cover: false,
                thumb: Default::default(),
                downloaded: false,
            },
        };
        ui.set_selected_id(item.id.clone());
        ui.invoke_open_library(item);
        // DRX_DEMO_THEN=artist|album: once the track plays, follow its artist or album link.
        let then = std::cell::Cell::new(std::env::var("DRX_DEMO_THEN").ok());
        let started = std::cell::Cell::new(false);
        let (ui_w, songs2) = (ui.as_weak(), songs.clone());
        let t = slint::Timer::default();
        t.start(
            slint::TimerMode::Repeated,
            std::time::Duration::from_millis(500),
            move || {
                let Some(ui) = ui_w.upgrade() else { return };
                if !started.get()
                    && songs2.len() > 0
                    && !ui.get_playing()
                    && ui.get_current_index() < 0
                {
                    started.set(true);
                    ui.invoke_play(0);
                }
                let artist = ui.get_now_artist_id();
                let album = ui.get_now_album_id();
                match then.take().as_deref() {
                    Some("artist") if !artist.is_empty() => ui.invoke_open_artist(artist),
                    Some("album") if !album.is_empty() => ui.invoke_open_album(album),
                    other => then.set(other.map(str::to_string)),
                }
            },
        );
        std::mem::forget(t);
    }

    // System media controls (media keys, volume flyout, lock screen) and the tray.
    os::wire_title_bar(&ui);
    likes_ui::wire(&ui, &app);
    track_menu::wire(&ui, &app);
    versions_ui::wire(&ui, &app);
    playlists_ui::wire(&ui, &app);
    friends_view::wire(&ui, &app);
    viewer::wire(&ui, &app);
    yt_view::wire(&ui, &app);
    portrait_view::wire(&ui, &app);
    rooms_ui::wire(&ui, &app);
    sleep_ui::wire(&ui, &app);
    queue_ui::wire(&ui, &app);
    lyrics_ui::wire(&ui, &app);
    settings_view::wire(&ui, &app);
    sound_ui::wire(&ui, &app);
    stats_view::wire_wrapped(&ui, &app);
    app.apply_playback_prefs();
    discord_ui::start(&app);
    app.keep_queue_going();
    app.keep_sponsorblock();
    app.keep_scrobbling();
    downloads_ui::wire(&ui, &app);
    {
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        ui.on_open_friends(move || {
            if let Some(ui) = ui_w.upgrade() {
                nav::go_page(&ui, &app2, nav::Page::friends());
            }
        });
    }
    // Playlist import from a file (CSV, M3U).
    {
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        ui.global::<LibraryUi>().on_import_file(move || {
            let Some(path) = drx_platform::pick_file(
                "Импорт плейлиста",
                "Плейлисты (CSV, M3U)",
                "*.csv;*.m3u;*.m3u8;*.txt",
            ) else {
                return;
            };
            let (app3, ui_w2) = (app2.clone(), ui_w.clone());
            app2.runtime().spawn(async move {
                let got = app3.import_playlist_file(&path).await;
                let _ = ui_w2.upgrade_in_event_loop(move |ui| {
                    ui.set_toast(
                        match got {
                            Ok((name, n)) => {
                                format!("Плейлист «{name}» импортирован: {}", nav::tracks_word(n))
                            }
                            Err(e) => format!("Не получилось: {e}"),
                        }
                        .into(),
                    );
                });
            });
        });
    }
    // «Мой топ»: another period.
    {
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        ui.global::<PageChips>().on_pick(move |i| {
            if let (Some(ui), Some(p)) = (
                ui_w.upgrade(),
                drx_app::TopPeriod::ALL.get(i.max(0) as usize),
            ) {
                nav::set_top_period(&ui, &app2, *p);
            }
        });
    }
    // DRX_DEMO=chat[:<n>]: the n-th most recent chat opens after the chats load (checks by screenshot, no input).
    if let Some(rest) = std::env::var("DRX_DEMO")
        .ok()
        .and_then(|d| d.strip_prefix("chat").map(str::to_string))
    {
        let mut parts = rest.trim_start_matches(':').split(':');
        let n: usize = parts.next().and_then(|x| x.parse().ok()).unwrap_or(0);
        let select = parts.next() == Some("sel");
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        slint::Timer::single_shot(std::time::Duration::from_secs(6), move || {
            let Some(ui) = ui_w.upgrade() else { return };
            let mut previews = app2.chat_previews();
            previews.sort_by_key(|a| std::cmp::Reverse(a.ts));
            if let Some(p) = previews.get(n) {
                nav::go_page(&ui, &app2, nav::Page::friends());
                ui.invoke_friend_open(p.peer.clone().into());
                if select {
                    let last = slint::Model::row_count(&ui.get_friend_chat()) as i32;
                    ui.invoke_friend_chat_action(last - 1, "select".into());
                    ui.invoke_friend_chat_action(last - 2, "select".into());
                }
            }
        });
    }
    // Export the list on screen (CSV / M3U, the phone's PlaylistExporter) into «Загрузки».
    {
        let (app2, ui_w, songs2) = (app.clone(), ui.as_weak(), songs.clone());
        ui.on_export_view(move |format| {
            let Some(ui) = ui_w.upgrade() else { return };
            let name = ui.get_view_title().to_string();
            if format == "add" {
                playlists_ui::ask_add_list(&ui, &app2, songs2.handle(), name);
                return;
            }
            if format == "copy" {
                let (app3, ui_w2, h) = (app2.clone(), ui_w.clone(), songs2.handle());
                app2.runtime().spawn(async move {
                    let got = app3.copy_list_to_playlist(h, &name).await;
                    let _ = ui_w2.upgrade_in_event_loop(move |ui| {
                        ui.set_toast(
                            match got {
                                Ok((_, n)) => {
                                    format!("Плейлист «{name}» создан: {}", nav::tracks_word(n))
                                }
                                Err(e) => format!("Не получилось: {e}"),
                            }
                            .into(),
                        );
                    });
                });
                return;
            }
            if format == "download" {
                let (app3, ui_w2, h) = (app2.clone(), ui_w.clone(), songs2.handle());
                app2.runtime().spawn(async move {
                    let got = app3.download_list(h).await;
                    let _ = ui_w2.upgrade_in_event_loop(move |ui| {
                        ui.set_toast(
                            match got {
                                Ok(0) => "Все треки уже скачаны".to_string(),
                                Ok(n) => format!("В загрузки: {}", nav::tracks_word(n)),
                                Err(e) => format!("Не получилось: {e}"),
                            }
                            .into(),
                        );
                    });
                });
                return;
            }
            let Some(dir) = drx_platform::downloads_dir() else {
                ui.set_toast("Не нашлась папка «Загрузки»".into());
                return;
            };
            let (app3, ui_w2, h) = (app2.clone(), ui_w.clone(), songs2.handle());
            app2.runtime().spawn(async move {
                let got = app3.export_list(h, &name, &format, &dir).await;
                let _ = ui_w2.upgrade_in_event_loop(move |ui| {
                    ui.set_toast(
                        match got {
                            Ok(p) => format!(
                                "Сохранено в «Загрузки»: {}",
                                p.file_name()
                                    .map(|n| n.to_string_lossy().into_owned())
                                    .unwrap_or_default()
                            ),
                            Err(e) => format!("Не сохранилось: {e}"),
                        }
                        .into(),
                    );
                });
            });
        });
    }
    // «Поделиться» on a page: its link to the clipboard (the phone's AppLinks format).
    {
        let ui_w = ui.as_weak();
        ui.on_share_view(move || {
            let Some(ui) = ui_w.upgrade() else { return };
            let Some(page) = nav::current() else { return };
            let Some((kind, id)) = nav::share_target(&page) else {
                return;
            };
            let by = page
                .subtitle
                .rsplit(" · ")
                .next()
                .filter(|_| kind != "artist")
                .unwrap_or("")
                .to_string();
            track_menu::copy_share(&ui, &drx_app::share_text(kind, &id, &page.title, &by));
        });
    }
    // Links: an invite opens Friends with the code filled in (adding stays the owner's click, as on the phone where
    // the invite asks first); music goes through the search, which knows every link the phone shares.
    {
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        ui.on_open_link(move |link| {
            let Some(ui) = ui_w.upgrade() else { return };
            let link = link.trim().to_string();
            // A room link (the phone's metrolist.meowery.eu/listen?code=…, or drxwnify://listen?code=…): join it.
            if link.starts_with(drx_together::LINK_PREFIX) || link.starts_with("drxwnify://listen")
            {
                let code = drx_together::normalize_code(&link);
                if code.len() >= 4 {
                    nav::go_page(&ui, &app2, nav::Page::friends());
                    app2.room_start(&ui.get_friends_me_name(), Some(&code));
                    return;
                }
            }
            let invite = link
                .strip_prefix("drxwnify://add/")
                .or_else(|| link.strip_prefix(drx_social::friends::INVITE_BASE))
                .map(|rest| rest.split(['?', '#', '/']).next().unwrap_or("").to_string())
                .filter(|code| !code.is_empty());
            match invite {
                Some(code) => {
                    nav::go_page(&ui, &app2, nav::Page::friends());
                    ui.set_friends_add_text(code.into());
                    ui.set_toast(
                        "Приглашение в друзья: нажмите «Добавить», чтобы отправить заявку".into(),
                    );
                }
                None => match drx_app::link_page(&link) {
                    Some(("album", id)) => ui.invoke_open_album(id.into()),
                    Some((_, id)) => ui.invoke_open_artist(id.into()),
                    None => nav::go_page(
                        &ui,
                        &app2,
                        nav::Page::search(&link, drx_app::SearchSource::Main),
                    ),
                },
            }
        });
    }
    let first_link = os::launch_argument();
    if !first_link.is_empty() {
        let ui_w = ui.as_weak();
        slint::Timer::single_shot(std::time::Duration::from_millis(600), move || {
            if let Some(ui) = ui_w.upgrade() {
                ui.invoke_open_link(first_link.into());
            }
        });
    }
    os::register_scheme();
    let platform = os::start(&ui, &app, Some(&guard));
    chat_notify::start(&ui, &app, platform.clone());
    {
        let (app2, ui_w, platform) = (app.clone(), ui.as_weak(), platform.clone());
        let (app3, ui_w3) = (app.clone(), ui.as_weak());
        ui.on_set_autostart(move |on| {
            let Some(ui) = ui_w3.upgrade() else { return };
            if let Err(e) = os::set_autostart(on) {
                ui.set_toast(format!("Не удалось изменить автозапуск: {e}").into());
            }
            settings_view::fill(&ui, &app3);
        });
        ui.on_set_hotkeys(move |on| {
            let _ = app2.set_pref(os::HOTKEYS_KEY, drx_core::prefs::PrefValue::Bool(on));
            if let Some(p) = &platform {
                os::apply_hotkeys(p, &app2);
            }
            if let Some(ui) = ui_w.upgrade() {
                settings_view::fill(&ui, &app2);
            }
        });
    }

    // Own hotkey combinations (settings): recording lets the keys through, then they are registered again.
    {
        let p = platform.clone();
        ui.on_hotkey_start(move |_| {
            if let Some(p) = &p {
                p.set_hotkeys(Vec::new());
            }
        });
        let reapply = {
            let (app2, p) = (app.clone(), platform.clone());
            move |ui: &MainWindow| {
                if let Some(p) = &p {
                    os::apply_hotkeys(p, &app2);
                }
                settings_view::fill_hotkeys(ui, &app2);
            }
        };
        let (app2, ui_w, re) = (app.clone(), ui.as_weak(), reapply.clone());
        ui.on_hotkey_captured(move |id, text, ctrl, alt, shift| {
            let Some(ui) = ui_w.upgrade() else { return };
            match hotkeys::vk_of(&text) {
                Some(key) if ctrl || alt || shift => {
                    hotkeys::set(
                        &app2,
                        id as u32,
                        Some(drx_platform::Hotkey {
                            id: id as u32,
                            ctrl,
                            alt,
                            shift,
                            key,
                        }),
                    );
                    ui.set_hotkey_recording(-1);
                    re(&ui);
                }
                Some(_) => ui.set_toast("Нужен Ctrl, Alt или Shift вместе с клавишей".into()),
                None => ui.set_toast("Эту клавишу нельзя назначить".into()),
            }
        });
        let (ui_w, re) = (ui.as_weak(), reapply.clone());
        ui.on_hotkey_cancel(move || {
            if let Some(ui) = ui_w.upgrade() {
                re(&ui);
            }
        });
        let (app2, ui_w, re) = (app.clone(), ui.as_weak(), reapply.clone());
        ui.on_hotkey_reset(move |id| {
            hotkeys::reset(&app2, id as u32);
            if let Some(ui) = ui_w.upgrade() {
                re(&ui);
            }
        });
        let (app2, ui_w, re) = (app.clone(), ui.as_weak(), reapply);
        ui.on_hotkey_off(move |id| {
            hotkeys::set(&app2, id as u32, None);
            if let Some(ui) = ui_w.upgrade() {
                re(&ui);
            }
        });
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        ui.on_window_key(move |text, ctrl, alt, shift| {
            let Some(ui) = ui_w.upgrade() else {
                return false;
            };
            match hotkeys::vk_of(&text)
                .and_then(|vk| hotkeys::action_for(&app2, ctrl, alt, shift, vk))
            {
                Some(id)
                    if os::hotkeys_on(&app2)
                        && !drx_core::paths::test_run("DRX_HOTKEYS")
                        && !hotkeys::is_taken(id) =>
                {
                    false
                }
                Some(id) => {
                    os::perform(&ui, &app2, id);
                    true
                }
                None => false,
            }
        });
    }

    // Started with Windows: open minimised (after the window exists).
    if os::started_minimized() {
        let ui_w = ui.as_weak();
        slint::Timer::single_shot(std::time::Duration::from_millis(50), move || {
            if let Some(ui) = ui_w.upgrade() {
                use slint::winit_030::WinitWindowAccessor;
                ui.window().with_winit_window(|w| w.set_minimized(true));
            }
        });
    }

    if let Some(result) = restored {
        match result {
            Ok(()) => ui.set_toast("Резервная копия восстановлена".into()),
            Err(message) => backup_ui::failed(&ui, message),
        }
    }
    #[cfg(windows)]
    let _cpu_watch = perf::watch_cpu(&ui);
    perf::start_tour(&ui, &app);
    ui.run().expect("run UI");
    app.save_queue();
    app.flush_prefs();
    backup_ui::finish_restart();
}

thread_local! {
    static LYRICS: std::cell::RefCell<Option<std::sync::Arc<drx_lyrics::Lyrics>>> = const { std::cell::RefCell::new(None) };
    static LIBRARY: std::cell::RefCell<Option<Rc<lazy_library::LazyLibrary>>> = const { std::cell::RefCell::new(None) };
    static LIB_VIEW: std::cell::RefCell<Option<drx_app::LibraryView>> = const { std::cell::RefCell::new(None) };
    static LIB_REQUEST: std::cell::RefCell<ViewRequest> = const { std::cell::RefCell::new(ViewRequest::new()) };
    static MUSIC_REQUEST: std::cell::RefCell<ViewRequest> = const { std::cell::RefCell::new(ViewRequest::new()) };
}

fn library_model(ui: &MainWindow, app: &App) -> Rc<lazy_library::LazyLibrary> {
    LIBRARY.with(|l| {
        l.borrow_mut()
            .get_or_insert_with(|| {
                let m = Rc::new(lazy_library::LazyLibrary::new(app.clone()));
                ui.set_library(ModelRc::from(m.clone()));
                m
            })
            .clone()
    })
}

// Cancelling a task also drops delayed lookups. The serial covers the short
// interval between a finished lookup and its callback on the window thread.
struct ViewRequest {
    serial: u64,
    pending: Option<tokio::task::JoinHandle<()>>,
}
impl ViewRequest {
    const fn new() -> Self {
        Self {
            serial: 0,
            pending: None,
        }
    }
    fn begin(&mut self) -> u64 {
        if let Some(task) = self.pending.take() {
            task.abort();
        }
        self.serial = self.serial.wrapping_add(1);
        self.serial
    }
}

fn open_music_page(
    ui: &MainWindow,
    app: &App,
    id: String,
    artist: bool,
    title: String,
    thumb: String,
) {
    let generation = nav::generation();
    let serial = MUSIC_REQUEST.with_borrow_mut(ViewRequest::begin);
    let (weak, worker) = (ui.as_weak(), app.clone());
    let task = app.runtime().spawn(async move {
        let spec = if artist {
            worker.artist_page(&id).await
        } else {
            worker.album_page(&id).await
        };
        let _ = weak.upgrade_in_event_loop(move |ui| {
            if nav::generation() != generation || MUSIC_REQUEST.with_borrow(|r| r.serial != serial)
            {
                return;
            }
            let selected = if title.is_empty() { "" } else { id.as_str() };
            let page =
                nav::Page::list(spec, &title, selected, (!thumb.is_empty()).then_some(thumb));
            nav::go_page(&ui, &worker, page);
        });
    });
    MUSIC_REQUEST.with_borrow_mut(|r| r.pending = Some(task));
}

fn refresh_library(ui: &MainWindow, app: &App, songs: &LazySongs) {
    let view =
        LIB_VIEW.with_borrow_mut(|v| v.get_or_insert_with(|| app.library_view_saved()).clone());
    sync_library_view(ui, &view);
    let serial = LIB_REQUEST.with_borrow_mut(ViewRequest::begin);
    let (weak, worker, len) = (ui.as_weak(), app.clone(), songs.len());
    let task = app.runtime().spawn(async move {
        if !view.query.is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(110)).await;
        }
        let result = worker.library_view(&view).await;
        let _ = weak.upgrade_in_event_loop(move |ui| {
            if LIB_REQUEST.with_borrow(|r| r.serial != serial) {
                return;
            }
            let Ok(entries) = result else {
                ui.set_toast("Не удалось обновить библиотеку".into());
                return;
            };
            let lib = library_model(&ui, &worker);
            lib.set(entries);
            let filtered = view.filter.is_some() || !view.query.is_empty();
            let count = nav::songs().map_or(len, |s| s.len());
            ui.set_empty_library(!filtered && count == 0 && lib.len() <= 1);
        });
    });
    LIB_REQUEST.with_borrow_mut(|r| r.pending = Some(task));
}

fn sync_library_view(ui: &MainWindow, v: &drx_app::LibraryView) {
    use drx_app::{LibraryGroup, MixSort};
    ui.set_lib_filter(
        match v.filter {
            Some(LibraryGroup::Playlists) => "playlists",
            Some(LibraryGroup::Albums) => "albums",
            Some(LibraryGroup::Artists) => "artists",
            _ => "",
        }
        .into(),
    );
    ui.set_lib_sort(
        match v.sort {
            MixSort::Added => "added",
            MixSort::Name => "name",
            MixSort::Updated => "updated",
        }
        .into(),
    );
    ui.set_lib_descending(v.descending);
}

/// Changes the library view, saves it (except the search) and redraws the panel.
fn change_library_view(
    ui: &MainWindow,
    app: &App,
    songs: &LazySongs,
    f: impl FnOnce(&mut drx_app::LibraryView),
) {
    LIB_VIEW.with_borrow_mut(|v| {
        let view = v.get_or_insert_with(|| app.library_view_saved());
        let before = (view.filter, view.sort, view.descending);
        f(view);
        if before != (view.filter, view.sort, view.descending) {
            let _ = app.save_library_view(view);
        }
    });
    refresh_library(ui, app, songs);
}

/// Cover size in list rows (px; decoded once at this size).
pub const ROW_COVER: u32 = 84;
pub const NOW_COVER: u32 = 560;
/// Cover next to an album/artist page title.
pub const HEADER_COVER: u32 = 240;
/// Release cards on an artist page.
pub const RELEASE_COVER: u32 = 256;

/// A cover as a Slint image when it is cached; otherwise asks the core to load it (ImageReady follows).
pub fn cover(app: &App, url: &str, size: u32) -> Option<slint::Image> {
    cover_r(app, url, size, 0.0)
}

/// Largest corner of covers in rows and the player bar (logical px), as `Grid.row-cover-radius`.
pub const ROW_COVER_R: f32 = 5.0;

/// The covers' radius (logical px), set when a theme is applied: covers get their corners from it.
static COVER_RADIUS: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(12f32.to_bits());

pub fn set_cover_radius(r: f32) {
    COVER_RADIUS.store(r.to_bits(), std::sync::atomic::Ordering::Relaxed);
}

/// Corner radius in decoded pixels for a cover decoded at `decoded` px and drawn at `shown` logical px:
/// the theme's radius, capped at `max` (small covers get smaller corners), 0 for square themes.
pub fn theme_r(max: f32, decoded: u32, shown: f32) -> f32 {
    let r = f32::from_bits(COVER_RADIUS.load(std::sync::atomic::Ordering::Relaxed)).min(max);
    r * decoded as f32 / shown
}

/// A cover with rounded corners baked into its pixels (`radius` in decoded px; size/2 = a circle). The software
/// renderer does not clip images to rounded rectangles, so the corners are made transparent here, antialiased.
pub fn cover_r(app: &App, url: &str, size: u32, radius: f32) -> Option<slint::Image> {
    covers::get(app, url, size, radius, round_corners)
}

fn round_corners(px: &mut [slint::Rgba8Pixel], n: usize, r: f32) {
    let span = r.ceil() as usize;
    for y in 0..span.min(n) {
        for x in 0..span.min(n) {
            // Distance from the pixel centre to the corner circle's centre.
            let dx = r - (x as f32 + 0.5);
            let dy = r - (y as f32 + 0.5);
            let d = (dx * dx + dy * dy).sqrt();
            let a = (r - d + 0.5).clamp(0.0, 1.0);
            if a >= 1.0 {
                continue;
            }
            for (cx, cy) in [
                (x, y),
                (n - 1 - x, y),
                (x, n - 1 - y),
                (n - 1 - x, n - 1 - y),
            ] {
                let p = &mut px[cy * n + cx];
                p.a = (p.a as f32 * a) as u8;
            }
        }
    }
}

/// «1 234 567» (no-break spaces between thousands).
pub fn group_digits(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push('\u{a0}');
        }
        out.push(c);
    }
    out
}

pub fn fmt_time(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    format!("{}:{:02}", s / 60, s % 60)
}
