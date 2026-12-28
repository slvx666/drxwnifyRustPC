//! Render the real native layouts without opening a desktop window or touching a
//! user's profile. Set DRX_TEST_FRAMES to a directory to keep the rendered PNGs.
use super::*;
use slint::platform::{
    Platform, WindowAdapter,
    software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
};
use slint::{Model, VecModel};

struct Headless;
impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
    }
}

fn model<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(v))
}

fn frame(ui: &MainWindow, name: &str, w: u32, h: u32) {
    ui.window().set_size(slint::PhysicalSize::new(w, h));
    slint::platform::update_timers_and_animations();
    let pixels = ui.window().take_snapshot().expect("render native screen");
    assert_eq!((pixels.width(), pixels.height()), (w, h));
    let bytes = pixels.as_bytes();
    assert!(
        bytes.chunks_exact(4).step_by(101).any(|p| p != &bytes[..4]),
        "blank {name}"
    );
    if let Some(dir) = std::env::var_os("DRX_TEST_FRAMES") {
        let path = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&path).unwrap();
        image::save_buffer(
            path.join(format!("{name}-{w}.png")),
            bytes,
            w,
            h,
            image::ColorType::Rgba8,
        )
        .unwrap();
    }
}

// Send pointer events directly to the software window. This also exercises
// the ListView's event handling, which can swallow a child's vertical drag.
fn drag(ui: &MainWindow, x: f32, from: f32, to: f32) {
    use slint::platform::{PointerEventButton, WindowEvent};
    let position = |y| slint::LogicalPosition::new(x, y);
    let send = |event| {
        ui.window().dispatch_event(event);
    };
    send(WindowEvent::PointerMoved {
        position: position(from),
    });
    send(WindowEvent::PointerPressed {
        position: position(from),
        button: PointerEventButton::Left,
    });
    for i in 1..=8 {
        send(WindowEvent::PointerMoved {
            position: position(from + (to - from) * i as f32 / 8.),
        });
    }
    send(WindowEvent::PointerReleased {
        position: position(to),
        button: PointerEventButton::Left,
    });
    slint::platform::update_timers_and_animations();
}

#[test]
fn renders_mini_pages_at_supported_widths() {
    slint::platform::set_platform(Box::new(Headless)).expect("set offscreen platform");
    let dir = tempfile::tempdir().unwrap();
    let app = App::start(Profile::at(dir.path()), EditionProfile::mini()).unwrap();
    let ui = MainWindow::new().unwrap();
    themes::apply(&ui, "tategaki", false);
    ui.global::<Anim>().set_page(0);
    ui.set_library(model(vec![
        LibItem {
            kind: "liked".into(),
            title: "Любимые треки".into(),
            subtitle: "Плейлист · 823 трека".into(),
            id: "liked".into(),
            ..Default::default()
        },
        LibItem {
            kind: "playlist".into(),
            title: "В дороге".into(),
            subtitle: "Плейлист · 54 трека".into(),
            id: "playlist:1".into(),
            ..Default::default()
        },
    ]));
    ui.set_view_home(true);
    ui.set_view_title("Главная".into());
    ui.global::<HomeGrid>().set_picks(model((0..24).map(|i| HomeCard {
        title: format!("Трек {}", i + 1).into(), subtitle: "Исполнитель".into(), ..Default::default()
    }).collect()));
    frame(&ui, "grid", 1080, 740);
    frame(&ui, "grid", 1550, 930);
    // More shelves below the fold must not move the recommendations.
    let before = ui.window().take_snapshot().unwrap();
    ui.set_home_sections(model(vec![HomeSection::default(); 12]));
    frame(&ui, "grid-long", 1550, 930);
    let after = ui.window().take_snapshot().unwrap();
    for y in 210..490 {
        let start = (1550 * y + 550) * 4;
        let area = start..start + 400 * 4;
        assert_eq!(before.as_bytes()[area.clone()] == after.as_bytes()[area], true,
            "recommendations moved at y={y}");
    }
    // A wide window holds five columns. The dice consumes slot 9 only on page one.
    let picked = Rc::new(std::cell::Cell::new(-2));
    let event = picked.clone();
    ui.global::<HomeGrid>().on_play(move |i| event.set(i));
    drag(&ui, 1200., 187., 187.);
    frame(&ui, "grid-second", 1550, 930);
    for row in 0..2 {
        for col in 0..5 {
            let y = 298. + row as f32 * 182.;
            drag(&ui, 400. + col as f32 * 182., y, y);
            assert_eq!(picked.get(), 9 + row * 5 + col);
        }
    }
    ui.set_home_sections(model(Vec::new()));
    ui.set_view_home(false);
    ui.global::<HomeGrid>().set_picks(model(Vec::new()));
    ui.set_now_title("Первая весна".into());
    ui.set_now_artists("Линии".into());
    ui.set_now_id("demo".into());
    ui.set_now_info("На другой стороне города".into());
    ui.set_duration("3:54".into());
    ui.set_duration_s(234.);
    let side = ui.global::<SideArtist>();
    side.set_name("Линии".into());
    side.set_catalog_id("demo".into());
    side.set_details("58 354 слушателя за месяц · инди-рок".into());
    side.set_credits(model(vec![SideCredit { name: "Линии".into(), id: "demo".into() }]));
    ui.show().unwrap();
    frame(&ui, "side-top", 1440, 900);
    drag(&ui, 1330., 735., 140.);
    frame(&ui, "side-bottom", 1440, 900);
    drag(&ui, 1330., 140., 735.);
    side.set_name(Default::default());
    side.set_credits(Default::default());
    settings_view::wire(&ui, &app);
    lyrics_ui::wire(&ui, &app);
    let prefs = ui.global::<LyricsPrefs>();
    prefs.invoke_change(50, 2, false);
    assert_eq!(app.pref_f32("lyricsTextSize"), Some(48.));
    assert_eq!(
        app.pref_string("lyricsTextPosition").as_deref(),
        Some("RIGHT")
    );
    assert_eq!(app.pref_bool("lyricsClick"), Some(false));
    prefs.invoke_change(24, 1, true);
    settings_view::fill(&ui, &app);
    let settings = ui.global::<SettingsUi>();
    ui.set_view_settings(true);
    ui.show().unwrap();
    for (w, h) in [(1080, 640), (1550, 930)] {
        for (i, name) in [
            "appearance",
            "audio",
            "sources",
            "accounts",
            "privacy",
            "data",
            "keys",
        ]
        .iter()
        .enumerate()
        {
            settings.set_active_tab(i as i32);
            frame(&ui, name, w, h);
        }
    }
    settings.set_query("звук".into());
    settings.invoke_find("звук".into());
    assert!(settings.get_jumps().row_count() + settings.get_results().row_count() > 0);
    frame(&ui, "find", 1080, 640);
    settings.set_query("".into());
    settings.set_active_tab(5);
    let restore = ui.global::<RestoreUi>();
    restore.set_has_snapshot(true);
    frame(&ui, "snapshot", 1080, 640);
    restore.set_relogin_youtube(true);
    restore.set_accounts(model(vec![
        "Spotify".into(),
        "Яндекс Музыка".into(),
        "ВКонтакте".into(),
    ]));
    restore.set_selected(2);
    restore.set_summary("Треков — 823    ·    Плейлистов — 27".into());
    restore.set_has_vk(true);
    restore.set_has_list(true);
    restore.set_saved_count(341);
    restore.set_removed_count(25);
    restore.set_saved_only(true);
    restore.set_skip_removed(true);
    restore.set_phase(2);
    frame(&ui, "restore", 1080, 640);
    restore.set_has_list(false);
    restore.set_saved_count(0);
    frame(&ui, "legacy", 1080, 640);
    restore.set_has_list(true);
    restore.set_saved_count(150842);
    restore.set_removed_count(32501);
    restore.set_saved_only(false);
    frame(&ui, "restore-full", 1080, 640);
    restore.set_phase(0);
    ui.set_view_settings(false);
    ui.set_view_friends(true);
    frame(&ui, "no-profile", 1080, 640);
    ui.set_friends_available(true);
    ui.set_friends_me_name("Саша".into());
    ui.set_friends_me_initial("С".into());
    ui.set_friends_me_code("npub1…q88".into());
    ui.set_friends_cards(model(
        [
            "Алиса",
            "Николай Громов",
            "Мария",
            "Ник с очень длинным именем",
        ]
        .into_iter()
        .enumerate()
        .map(|(i, name)| FriendCardItem {
            name: name.into(),
            pinned: i == 0,
            initial: name.chars().next().unwrap().to_string().into(),
            live: i % 2 == 0,
            has_track: i != 2,
            unread: if i == 0 { 3 } else { 0 },
            preview: "Новая музыка в пятницу".into(),
            status: if i % 2 == 0 {
                "слушает сейчас"
            } else {
                "был в сети 2 ч назад"
            }
            .into(),
            track_title: "Первая весна".into(),
            track_artist: "Линии".into(),
            ..Default::default()
        })
        .collect(),
    ));
    for (w, h) in [(1080, 640), (1550, 930)] {
        frame(&ui, "friends", w, h);
    }
    ui.set_picker_items(model(vec![
        MusicChoice { title: "Test track".into(), by: "Artist".into(), folder: false, share: true },
        MusicChoice { title: "Local playlist".into(), by: "12".into(), folder: true, share: false },
    ]));
    ui.set_picker_open(true);
    for tab in 0..3 {
        ui.set_picker_tab(tab);
        frame(&ui, &format!("music-picker-{tab}"), 1080, 640);
    }
    ui.set_picker_open(false);
    ui.set_friends_requests(model(vec![FriendRequestItem {
        name: "Станислав".into(),
        initial: "С".into(),
        when: "5 минут назад".into(),
        ..Default::default()
    }]));
    frame(&ui, "requests", 1080, 640);
    ui.set_friends_add_text("Алиса".into());
    frame(&ui, "invite", 1080, 640);
    ui.set_view_friends(false);
    ui.set_friends_add_text("".into());
    ui.set_view_search(true);
    ui.set_view_title("Поиск".into());
    ui.set_search_chips(model(
        [
            "Везде",
            "Spotify",
            "Медиатека",
            "Яндекс",
            "ВК",
            "YT Music",
            "SoundCloud",
            "Bandcamp",
            "Audius",
        ]
        .into_iter()
        .enumerate()
        .map(|(i, c)| SourceChip {
            label: c.into(),
            selected: i == 0,
        })
        .collect(),
    ));
    ui.set_search_text("Первая весна".into());
    ui.set_search_tracks(model(vec![SongItem {
        id: "demo".into(),
        index: 1,
        title: "Первая весна".into(),
        artists: "Линии".into(),
        duration: "3:54".into(),
        ..Default::default()
    }]));
    ui.set_search_tracks_total(1);
    frame(&ui, "search", 1080, 640);
    let v = ui.global::<VersionsUi>();
    v.set_choices(model(
        ["ВКонтакте", "YouTube", "SoundCloud", "Bandcamp", "Audius"]
            .into_iter()
            .enumerate()
            .map(|(i, p)| VersionItem {
                source: p.into(),
                title: "Первая весна".into(),
                detail: "Линии · 3:54".into(),
                pinned: i == 0,
            })
            .collect(),
    ));
    v.set_visible(true);
    frame(&ui, "versions", 1080, 640);
    v.set_visible(false);
    ui.set_view_search(false);
    ui.set_lyrics_open(true);
    ui.set_lyrics_synced(true);
    ui.set_lyrics_lines(model(
        [
            "Над городом рассвет",
            "По пустому проспекту",
            "За последним трамваем",
            "Идёт весна",
        ]
        .iter()
        .enumerate()
        .map(|(i, s)| LyricLine {
            text: (*s).into(),
            time_ms: i as i32 * 2000,
        })
        .collect(),
    ));
    ui.set_lyrics_current(1);
    frame(&ui, "lyrics", 1080, 640);
    ui.set_lyrics_open(false);
    ui.set_view_is_page(true);
    ui.set_view_title("Музыка для долгих поездок по ночному городу".into());
    ui.set_view_kind("ПЛЕЙЛИСТ".into());
    ui.set_view_subtitle("12 треков · 46 мин".into());
    ui.set_view_can_edit(true);
    ui.set_view_can_play(true);
    let list: Vec<_> = (0..12)
        .map(|i| SongItem {
            id: format!("demo{i}").into(),
            index: i + 1,
            title: format!("Первая весна (часть {})", i + 1).into(),
            artists: "Линии, На другой стороне города".into(),
            artist_id: "artist".into(),
            liked: i % 3 == 0,
            downloaded: i % 2 == 0,
            duration: "3:54".into(),
            ..Default::default()
        })
        .collect();
    ui.set_songs(model(list.clone()));
    ui.set_queue_now(list[0].clone());
    ui.set_queue_has_now(true);
    ui.set_queue_items(model(list[1..].to_vec()));
    ui.set_queue_open(true);
    frame(&ui, "queue", 1080, 640);
    frame(&ui, "playlist", 1550, 930);
    let queue_move = Rc::new(std::cell::Cell::new(None));
    let playlist_move = Rc::new(std::cell::Cell::new(None));
    let q = queue_move.clone();
    let p = playlist_move.clone();
    ui.on_queue_move(move |a, b| q.set(Some((a, b))));
    ui.global::<PageState>()
        .on_move_playlist_row(move |a, b| p.set(Some((a, b))));
    let played = Rc::new(std::cell::Cell::new(None));
    let play = played.clone();
    ui.on_queue_play(move |i| play.set(Some(i)));
    drag(&ui, 1280., 258., 370.);
    assert_eq!(queue_move.get(), Some((0, 2)), "queue drag");
    assert_eq!(played.get(), None, "reorder must not start playback");
    drag(&ui, 1280., 258., 259.);
    assert_eq!(played.get(), Some(0), "a click remains a click");
    drag(&ui, 920., 289., 417.);
    assert_eq!(playlist_move.get(), Some((0, 2)), "playlist drag");
    playlist_move.set(None);
    ui.global::<PageState>().set_playlist_locked(true);
    frame(&ui, "locked", 1550, 930);
    drag(&ui, 920., 289., 417.);
    assert_eq!(playlist_move.get(), None, "locked playlist must ignore reorder");
    ui.global::<PageState>().set_playlist_locked(false);
    ui.set_playing(false);
    ui.set_playback_error_toast("Не удалось включить: источник недоступен".into());
    ui.set_toast(ui.get_playback_error_toast());
    ui.set_upcoming(model(vec![QueueItem::default()]));
    frame(&ui, "retry", 1080, 640);
    let retry = Rc::new(std::cell::Cell::new(false));
    let skip = Rc::new(std::cell::Cell::new(false));
    let flag = retry.clone();
    ui.on_toggle(move || flag.set(true));
    let flag = skip.clone();
    ui.on_next(move || flag.set(true));
    drag(&ui, 751., 510., 510.);
    assert!(skip.get() && !retry.get() && ui.get_toast().is_empty());
    ui.set_toast(ui.get_playback_error_toast());
    frame(&ui, "retry", 1080, 640);
    drag(&ui, 658., 510., 510.);
    assert!(retry.get() && ui.get_toast().is_empty());
    ui.set_upcoming(model(Vec::new()));
    ui.set_toast("".into());
    ui.set_playback_error_toast("".into());
    ui.global::<Grid>().set_lib_width(480.);
    ui.global::<Grid>().set_side_width(520.);
    frame(&ui, "compressed", 1080, 640);
    ui.global::<Grid>().set_lib_width(280.);
    ui.global::<Grid>().set_side_width(300.);
    ui.set_view_can_edit(false);
    ui.set_queue_open(false);
    ui.set_view_kind("ЗАГРУЗКИ".into());
    ui.set_view_title("Загрузки".into());
    let downloads = ui.global::<DownloadsUi>();
    downloads.set_jobs(model(vec![
        DownloadJob {
            label: "Дорога · Море".into(),
            id: "1".into(),
            active: true,
            ..Default::default()
        },
        DownloadJob {
            label: "Первая весна · Линии".into(),
            id: "2".into(),
            failed: true,
            detail: "Не удалось открыть источник аудио".into(),
            ..Default::default()
        },
        DownloadJob {
            label: "На другой стороне города · Линии".into(),
            id: "3".into(),
            ..Default::default()
        },
    ]));
    downloads.set_queued(2);
    downloads.set_failed(1);
    downloads.set_percent(46);
    ui.set_downloads_label("2 · 46%".into());
    frame(&ui, "downloads", 1080, 640);
    themes::apply(&ui, "tategaki", true);
    ui.set_view_settings(true);
    settings.set_active_tab(3);
    frame(&ui, "day", 1080, 640);
    ui.hide().unwrap();
}

#[test]
fn pin_survives_reload_and_unpin_restores_order() {
    use drx_app::{LibraryEntry, LibraryGroup, LibraryKind};
    let dir = tempfile::tempdir().unwrap();
    let app = App::start(Profile::at(dir.path()), EditionProfile::mini()).unwrap();
    let entries = || [("liked", LibraryGroup::Liked), ("artist", LibraryGroup::Artists)]
        .into_iter().map(|(id, group)| LibraryEntry {
            kind: LibraryKind::Remote, id: id.into(), group, title: id.into(),
            subtitle: String::new(), thumbnail: None, pinned: id == "liked",
            added_ms: 0, updated_ms: 0,
        }).collect::<Vec<_>>();
    let lib = lazy_library::LazyLibrary::new(app.clone());
    lib.set(entries());
    let key = lib.row_data(1).unwrap().pin_key.to_string();
    lib.toggle_pin(key.clone()).unwrap();
    let lib = lazy_library::LazyLibrary::new(app.clone());
    lib.set(entries());
    let first = lib.row_data(0).unwrap();
    assert!(first.pinned);
    assert_eq!(first.id.as_str(), "artist");
    assert_eq!(first.kind.as_str(), "remote");
    lib.toggle_pin(key).unwrap();
    let lib = lazy_library::LazyLibrary::new(app);
    lib.set(entries());
    assert_eq!(lib.row_data(0).unwrap().id.as_str(), "liked");
    assert!(!lib.row_data(1).unwrap().pinned);
}
