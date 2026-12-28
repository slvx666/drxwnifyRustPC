//! The settings page in Mini: accounts (main one, which are in the library) and the look (theme, day/night).
//! Every change is written to `settings.preferences_pb` at once and applied without a restart.

use crate::{AccountRow, MainWindow, ThemeChip};
use drx_app::App;
use drx_catalog::model::Source;
use slint::{ComponentHandle, Model, ModelRc, VecModel};

fn key_of(s: Source) -> &'static str {
    match s {
        Source::Spotify => "SPOTIFY",
        Source::Yandex => "YANDEX",
        Source::Vk => "VK",
    }
}

pub fn source_of(key: &str) -> Option<Source> {
    match key {
        "SPOTIFY" => Some(Source::Spotify),
        "YANDEX" => Some(Source::Yandex),
        "VK" => Some(Source::Vk),
        _ => None,
    }
}

/// Fills the page from the current settings.
pub fn fill(ui: &MainWindow, app: &App) {
    let accounts: Vec<AccountRow> = app
        .accounts_state()
        .into_iter()
        .map(|a| AccountRow {
            key: key_of(a.source).into(),
            label: a.label.into(),
            linked: a.linked,
            main: a.main,
            tab: a.tab,
        })
        .collect();
    ui.set_settings_accounts(ModelRc::new(VecModel::from(accounts)));
    crate::perf::step("accounts");
    let day = crate::themes::current_day(app);
    let current = crate::themes::current_theme_id(app);
    let themes: Vec<ThemeChip> = crate::themes::list(day)
        .into_iter()
        .map(|(id, name, accent, bg)| ThemeChip {
            selected: id == current,
            id: id.into(),
            name: name.into(),
            accent,
            bg,
        })
        .collect();
    ui.set_settings_themes(ModelRc::new(VecModel::from(themes)));
    ui.set_day_theme(day);
    crate::perf::step("themes");
    ui.set_global_hotkeys(crate::os::hotkeys_on(app));
    ui.set_autostart(crate::os::autostart_on());
    crate::perf::step("autostart");
    fill_flags(ui, app);
    crate::perf::step("flags");
    fill_hotkeys(ui, app);
    crate::perf::step("hotkeys");
    crate::sound_ui::fill(ui, app);
    crate::perf::step("sound");
}

fn switch(key: &str, label: &str, hint: &str, on: bool, header: &str) -> crate::FlagItem {
    crate::FlagItem {
        key: key.into(),
        label: label.into(),
        hint: hint.into(),
        on,
        header: header.into(),
        options: ModelRc::default(),
        marks: ModelRc::default(),
    }
}

/// A row with a caption and a word, without a control.
fn switch_info(label: &str, hint: &str, header: &str) -> crate::FlagItem {
    let mut it = choice("info", label, hint, &[], Vec::new(), header);
    it.options = ModelRc::default();
    it
}

fn choice(
    key: &str,
    label: &str,
    hint: &str,
    options: &[&str],
    marks: Vec<bool>,
    header: &str,
) -> crate::FlagItem {
    let options: Vec<slint::SharedString> = options.iter().map(|o| (*o).into()).collect();
    crate::FlagItem {
        key: key.into(),
        label: label.into(),
        hint: hint.into(),
        on: false,
        header: header.into(),
        options: ModelRc::new(VecModel::from(options)),
        marks: ModelRc::new(VecModel::from(marks)),
    }
}

/// «Засчитывать прослушивание после» (historyDuration, seconds; the phone's slider goes 1..100).
const HISTORY_SECONDS: [f32; 5] = [10.0, 20.0, 30.0, 45.0, 60.0];
/// The audiences this side offers (VERIFIED is the developer's own).
const AUDIENCES: [(drx_social::friends::Audience, &str); 3] = [
    (drx_social::friends::Audience::Nobody, "Никто"),
    (drx_social::friends::Audience::Friends, "Друзья"),
    (drx_social::friends::Audience::Everyone, "Все"),
];

fn sponsor_categories(app: &App) -> Vec<String> {
    app.pref_string(drx_app::sponsorblock::CATEGORIES_PREF)
        .unwrap_or_else(|| drx_app::sponsorblock::DEFAULT.into())
        .split(',')
        .map(|c| c.trim().to_string())
        .filter(|c| !c.is_empty())
        .collect()
}

pub fn fill_flags(ui: &MainWindow, app: &App) {
    use crate::discord_ui::{ADVANCED_KEY, BUTTON_KEY, TYPE_KEY, TYPES};
    use drx_app::content::{AUDIO_QUALITY_KEY, QUALITIES};

    let mut sound = Vec::new();
    let mut content = Vec::new();
    let mut integrations = Vec::new();
    let mut privacy = Vec::new();

    // --- 1. Sound flags ---
    let q = app
        .pref_string(AUDIO_QUALITY_KEY)
        .unwrap_or_else(|| "AUTO".into());
    let names: Vec<&str> = QUALITIES.iter().map(|x| x.1).collect();
    sound.push(choice(
        AUDIO_QUALITY_KEY,
        "Качество звука",
        "Низкое качество экономит трафик YouTube и ускоряет подбор источника.",
        &names,
        QUALITIES.iter().map(|x| x.0 == q).collect(),
        "КАЧЕСТВО И ПОВЕДЕНИЕ",
    ));
    sound.push(switch(
        "autoSkipNextOnError",
        "Пропускать трек, если не включается",
        "Иначе воспроизведение останавливается на нём",
        app.pref_bool("autoSkipNextOnError").unwrap_or(false),
        "",
    ));
    sound.push(switch(
        "autoLoadMore",
        "Продолжать похожими",
        "Когда очередь кончается, следом идёт радио по последнему треку",
        app.pref_bool("autoLoadMore").unwrap_or(true),
        "",
    ));
    sound.push(switch(
        "persistentQueue",
        "Сохранять очередь",
        "После перезапуска — тот же трек с того же места",
        app.pref_bool("persistentQueue").unwrap_or(true),
        "",
    ));
    sound.push(choice(
        "autoeq",
        "Профиль AutoEq",
        "Файл ParametricEQ.txt для своих наушников (autoeq.app) — включится сразу",
        &["Выбрать файл…"],
        vec![false],
        "ЭКВАЛАЙЗЕР AUTOEQ",
    ));

    let pick_mode = app
        .pref_string(drx_app::content::PICK_MODE_KEY)
        .unwrap_or_default();
    let mode = match pick_mode.as_str() {
        "SPEED" => 1,
        "QUALITY" => 2,
        _ => 0,
    };
    content.push(choice(
        drx_app::content::PICK_MODE_KEY,
        "Подбор источника",
        if q == "LOW" {
            "При низком качестве всегда используется быстрый старт."
        } else {
            "Быстрый старт учитывает порядок ниже. В режиме «Качество» Mini дольше ждёт лучший вариант."
        },
        &["Авто", "Быстрый старт", "Качество"],
        (0..3).map(|i|i==mode).collect(),
        "ВОСПРОИЗВЕДЕНИЕ",
    ));

    // --- 2. Content flags ---
    let order = app.source_order();
    let n = order.len();
    let first = order
        .iter()
        .position(|(id, _, on)| *on && (*id != "VK" || app.has_vk()));
    for (i, (id, label, on)) in order.into_iter().enumerate() {
        let hint = match (i, on) {
            (_, false) => "Выключен",
            (_, true) if id == "VK" && !app.has_vk() => "Нужен аккаунт ВК",
            (_, true) if Some(i) == first => "Приоритет при равном качестве",
            (_, true) if id == "AUDIUS" || id == "BANDCAMP" => "Дополнительный источник",
            _ => "",
        };
        let opts = [
            if on {
                "Включён"
            } else {
                "Выключен"
            },
            "Выше",
            "Ниже",
        ];
        let usable: Vec<&str> = opts
            .iter()
            .enumerate()
            .filter(|(k, _)| !(*k == 1 && i == 0) && !(*k == 2 && i + 1 == n))
            .map(|(_, o)| *o)
            .collect();
        let marks = usable.iter().map(|o| *o == "Включён").collect();
        content.push(choice(
            &format!("src:{id}"),
            &format!("{}. {label}", i + 1),
            hint,
            &usable,
            marks,
            if i == 0 {
                "ПРИОРИТЕТ ИСТОЧНИКОВ"
            } else {
                ""
            },
        ));
    }
    content.push(switch(
        "enableLrclib",
        "LRCLIB",
        "Синхронные тексты, основной источник",
        app.pref_bool("enableLrclib").unwrap_or(true),
        "ТЕКСТЫ ПЕСЕН",
    ));
    content.push(switch(
        "enableBetterLyrics",
        "BetterLyrics",
        "Если в LRCLIB нет синхронного текста",
        app.pref_bool("enableBetterLyrics").unwrap_or(true),
        "",
    ));
    content.push(switch(
        "enableKugou",
        "KuGou",
        "Если не нашлось и там",
        app.pref_bool("enableKugou").unwrap_or(true),
        "",
    ));

    // --- 3. Integration flags ---
    let discord_on = app.pref_bool(crate::discord_ui::KEY).unwrap_or(false);
    integrations.push(switch(
        crate::discord_ui::KEY,
        "Статус в Discord",
        "Показывать текущий трек, пока Discord открыт на ПК.",
        discord_on,
        "DISCORD",
    ));
    let adv = app.pref_bool(ADVANCED_KEY).unwrap_or(false);
    integrations.push(switch(
        ADVANCED_KEY,
        "Расширенный статус Discord",
        "Свой тип активности и кнопка (когда «Статус в Discord» включён)",
        adv,
        "",
    ));
    if adv {
        let t = app
            .pref_string(TYPE_KEY)
            .unwrap_or_else(|| "listening".into())
            .to_lowercase();
        let names: Vec<&str> = TYPES.iter().map(|x| x.1).collect();
        integrations.push(choice(
            TYPE_KEY,
            "Тип активности",
            "",
            &names,
            TYPES.iter().map(|x| x.0 == t).collect(),
            "",
        ));
        integrations.push(switch(
            BUTTON_KEY,
            "Кнопка «Открыть в Drxwnify»",
            "",
            app.pref_bool(BUTTON_KEY).unwrap_or(true),
            "",
        ));
    }

    let lf = app.lastfm_state();
    match (&lf.user, lf.available) {
        (_, false) => integrations.push(switch_info(
            "Last.fm",
            "Нет ключа приложения Last.fm в этой сборке",
            "LAST.FM",
        )),
        (None, true) => {
            integrations.push(choice(
                "lastfm:account",
                "Аккаунт Last.fm",
                "Вход через браузер: подтвердите доступ на странице Last.fm",
                &["Войти через Last.fm"],
                vec![false],
                "LAST.FM",
            ));
        }
        (Some(u), true) => {
            integrations.push(choice(
                "lastfm:account",
                &format!("Аккаунт: {u}"),
                "",
                &["Выйти"],
                vec![false],
                "LAST.FM",
            ));
            integrations.push(switch(
                drx_app::lastfm::SCROBBLE_KEY,
                "Скробблинг",
                "Прослушанное попадает в профиль Last.fm (после половины трека или 3 минут)",
                lf.scrobble,
                "",
            ));
            integrations.push(switch(
                drx_app::lastfm::NOW_PLAYING_KEY,
                "«Сейчас слушает»",
                "Last.fm показывает, что играет прямо сейчас",
                lf.now_playing,
                "",
            ));
            integrations.push(switch(
                drx_app::lastfm::LOVE_KEY,
                "Отправлять лайки",
                "Лайк трека — «love» в Last.fm",
                lf.love,
                "",
            ));
        }
    }

    let sb_on = app
        .pref_bool(drx_app::sponsorblock::ENABLED_KEY)
        .unwrap_or(false);
    integrations.push(switch(
        drx_app::sponsorblock::ENABLED_KEY,
        "Пропускать немузыкальные вставки",
        "SponsorBlock: разговоры и заставки в клипах с YouTube",
        sb_on,
        "SPONSORBLOCK",
    ));
    let cats = sponsor_categories(app);
    let names: Vec<&str> = drx_app::sponsorblock::CATEGORIES
        .iter()
        .map(|(_, n)| *n)
        .collect();
    integrations.push(choice(
        "sb:cats",
        "Что пропускать",
        "В клипах с YouTube, когда включено «Пропускать немузыкальные вставки»",
        &names,
        drx_app::sponsorblock::CATEGORIES
            .iter()
            .map(|(k, _)| cats.iter().any(|c| c == k))
            .collect(),
        "",
    ));
    integrations.push(switch(
        drx_app::sponsorblock::TOAST_KEY,
        "Сообщать о пропуске",
        "Короткое уведомление, что именно пропущено",
        app.pref_bool(drx_app::sponsorblock::TOAST_KEY)
            .unwrap_or(false),
        "",
    ));

    // --- 4. Privacy & History flags ---
    if let Some(f) = app.friends() {
        let p = f.privacy();
        let marks = |a: drx_social::friends::Audience| {
            AUDIENCES
                .iter()
                .map(|(x, _)| *x == a)
                .collect::<Vec<bool>>()
        };
        let opts: Vec<&str> = AUDIENCES.iter().map(|(_, n)| *n).collect();
        privacy.push(choice(
            "privacy:now",
            "Кто видит, что я слушаю",
            "То, что публикует этот компьютер",
            &opts,
            marks(p.now),
            "ДРУЗЬЯ И ПРИВАТНОСТЬ",
        ));
        privacy.push(choice(
            "privacy:history",
            "Кто видит историю прослушиваний",
            "",
            &opts,
            marks(p.history),
            "",
        ));
        privacy.push(switch(
            "privacy:along",
            "Разрешить слушать вместе со мной",
            "Друзья могут включить «Слушать вместе»",
            p.listen_along,
            "",
        ));
        privacy.push(switch(
            "privacy:read",
            "Отметки «прочитано» и «печатает…»",
            "Друзья видят, что вы прочитали и пишете ответ",
            p.read_receipts,
            "",
        ));
        privacy.push(switch(
            "chat:notify",
            "Уведомления о сообщениях",
            "Уведомление Windows, когда окно свёрнуто",
            app.chat_notify_on(),
            "",
        ));
    }
    privacy.push(switch(
        drx_app::PAUSE_HISTORY_KEY,
        "Не записывать историю прослушиваний",
        "Пока включено, прослушанное не попадает в историю и к друзьям",
        app.pref_bool(drx_app::PAUSE_HISTORY_KEY).unwrap_or(false),
        "ИСТОРИЯ",
    ));
    let secs = app.pref_f32(drx_app::HISTORY_DURATION_KEY).unwrap_or(30.0);
    let near = HISTORY_SECONDS
        .iter()
        .enumerate()
        .min_by(|a, b| (a.1 - secs).abs().total_cmp(&(b.1 - secs).abs()))
        .map_or(2, |(i, _)| i);
    privacy.push(choice(
        drx_app::HISTORY_DURATION_KEY,
        "Засчитывать прослушивание после",
        "Короткие треки — почти целиком",
        &["10 с", "20 с", "30 с", "45 с", "60 с"],
        (0..HISTORY_SECONDS.len()).map(|i| i == near).collect(),
        "",
    ));
    privacy.push(switch(
        "pauseSearchHistory",
        "Не запоминать поиски",
        "Новые запросы не попадают в историю поиска",
        app.pref_bool("pauseSearchHistory").unwrap_or(false),
        "",
    ));

    let g = ui.global::<crate::SettingsUi>();
    g.set_sound(ModelRc::new(VecModel::from(sound)));
    g.set_content(ModelRc::new(VecModel::from(content)));
    g.set_integrations(ModelRc::new(VecModel::from(integrations)));
    g.set_privacy(ModelRc::new(VecModel::from(privacy)));
    if !g.get_query().is_empty() {
        find(ui, &g.get_query());
    }
}

const SEARCH_LINKS: &[(i32, &str, &str, &str)] = &[
    (
        0,
        "Оформление",
        "Темы, тексты песен и запуск с Windows",
        "тёмная день ночь автозапуск светлый режим фон цвета интерфейс размер шрифт выравнивание строка перемотка текст песни lyrics appearance theme startup",
    ),
    (
        1,
        "Звук",
        "Эквалайзер, баланс, кроссфейд и второй выход",
        "таймер сна темп тон скорость воспроизведение sleep timer pitch tempo speed кабель громкость устройство дисторшн тишина нормализация звук eq каналы equalizer audio sound balance crossfade output",
    ),
    (
        3,
        "Подключения",
        "Основной аккаунт, медиатека и интеграции",
        "аккаунты профиль подключить spotify вк vk вконтакте яндекс yandex лайки likes accounts connections library",
    ),
    (
        5,
        "Резервные копии",
        "Перенос с телефона и сохранение на ПК",
        "восстановить бэкап импорт android копия backup архив экспорт transfer restore import export phone data данные",
    ),
    (
        6,
        "Горячие клавиши",
        "Управление плеером с клавиатуры",
        "кнопки сочетания хоткеи комбинации назначить hotkeys hot keys keyboard shortcuts keybindings",
    ),
];

// Match drx_app::fold while reusing the same buffer for every row.
fn append_search_text(out: &mut String, text: &str) {
    let mut separate = !out.is_empty();
    for ch in text.chars().flat_map(char::to_lowercase) {
        if ch.is_alphanumeric() {
            if separate && !out.is_empty() {
                out.push(' ');
            }
            out.push(if ch == 'ё' { 'е' } else { ch });
            separate = false;
        } else if ch.is_whitespace() {
            separate = true;
        }
    }
}

fn section_keywords(section: &str) -> &'static str {
    match section {
        "LAST.FM" => "ластфм ласт фм scrobbling скробблинг",
        "DISCORD" => "дискорд статус presence rpc",
        "ЭКВАЛАЙЗЕР AUTOEQ" => "equalizer eq",
        _ => "",
    }
}

fn search_matches(query: &str, text: &str) -> bool {
    !query.is_empty() && query.split_whitespace().all(|word| text.contains(word))
}

fn matching_tabs<'a>(
    query: &'a str,
) -> impl Iterator<Item = (i32, &'static str, &'static str)> + 'a {
    let mut text = String::new();
    SEARCH_LINKS
        .iter()
        .filter_map(move |&(tab, title, detail, tags)| {
            text.clear();
            for field in [title, detail, tags] {
                append_search_text(&mut text, field);
            }
            search_matches(query, &text).then_some((tab, title, detail))
        })
}

fn find(ui: &MainWindow, raw: &str) {
    let g = ui.global::<crate::SettingsUi>();
    let query = drx_app::fold(raw);
    let mut text = String::new();
    let mut hits = Vec::new();
    for (name, aliases, flags) in [
        ("Звук", "sound audio", g.get_sound()),
        ("Источники", "sources", g.get_content()),
        (
            "Подключения",
            "интеграции integrations connections",
            g.get_integrations(),
        ),
        ("Приватность", "privacy", g.get_privacy()),
    ] {
        let mut section = slint::SharedString::from(name);
        let mut previous = slint::SharedString::default();
        for mut item in flags.iter() {
            if !item.header.is_empty() {
                section = item.header.clone();
            }
            text.clear();
            for field in [
                name,
                aliases,
                section.as_str(),
                section_keywords(&section),
                item.label.as_str(),
                item.hint.as_str(),
            ] {
                append_search_text(&mut text, field);
            }
            for option in item.options.iter() {
                append_search_text(&mut text, &option);
            }
            if !search_matches(&query, &text) {
                continue;
            }
            item.header = if previous == section {
                "".into()
            } else {
                section.clone()
            };
            previous = section.clone();
            hits.push(item);
        }
    }
    let links = matching_tabs(&query)
        .map(|(tab, title, detail)| crate::SettingsLink {
            tab,
            title: title.into(),
            detail: detail.into(),
        })
        .collect::<Vec<_>>();
    g.set_results(ModelRc::new(VecModel::from(hits)));
    g.set_jumps(ModelRc::new(VecModel::from(links)));
}

fn set_flag(ui: &MainWindow, app: &App, key: &str, on: bool) {
    match key {
        "privacy:along" | "privacy:read" => {
            if let Some(f) = app.friends() {
                let mut p = f.privacy();
                if key == "privacy:along" {
                    p.listen_along = on;
                } else {
                    p.read_receipts = on;
                }
                app.set_privacy(p);
            }
        }
        "chat:notify" => app.set_chat_notify(on),
        _ => {
            if let Err(e) = app.set_pref(key, drx_core::prefs::PrefValue::Bool(on)) {
                ui.set_toast(format!("Не удалось сохранить: {e}").into());
            }
            app.apply_playback_prefs();
            if key == "persistentQueue" {
                app.save_queue();
            }
            if key == crate::discord_ui::KEY {
                crate::discord_ui::set_enabled(app, on);
            }
            if key.starts_with("discord") {
                crate::discord_ui::refresh(app);
            }
        }
    }
    fill_flags(ui, app);
}

fn pick(ui: &MainWindow, app: &App, key: &str, i: usize) {
    use drx_core::prefs::PrefValue;
    match key {
        drx_app::content::PICK_MODE_KEY => {
            if let Some(value) = ["AUTO", "SPEED", "QUALITY"].get(i) {
                let _ = app.set_pref(key, PrefValue::String(value.to_string()));
                app.apply_content_prefs(drx_platform::user_locale());
            }
        }
        drx_app::HISTORY_DURATION_KEY => {
            if let Some(s) = HISTORY_SECONDS.get(i) {
                let _ = app.set_pref(key, PrefValue::Float(*s));
            }
        }
        "sb:cats" => {
            if let Some((cat, _)) = drx_app::sponsorblock::CATEGORIES.get(i) {
                let mut cats = sponsor_categories(app);
                if let Some(at) = cats.iter().position(|c| c == cat) {
                    cats.remove(at);
                } else {
                    cats.push((*cat).to_string());
                }
                let _ = app.set_pref(
                    drx_app::sponsorblock::CATEGORIES_PREF,
                    PrefValue::String(cats.join(",")),
                );
            }
        }
        "lastfm:account" => {
            if app.lastfm_state().user.is_some() {
                app.lastfm_sign_out();
                ui.set_toast("Вы вышли из Last.fm".into());
            } else {
                let (app2, ui_w) = (app.clone(), ui.as_weak());
                app.runtime().spawn(async move {
                    let begun = app2.lastfm_begin().await;
                    let (token, url) = match begun {
                        Ok(x) => x,
                        Err(e) => {
                            let _ = ui_w.upgrade_in_event_loop(move |ui| {
                                ui.set_toast(format!("Не получилось: {e}").into())
                            });
                            return;
                        }
                    };
                    let _ = ui_w.upgrade_in_event_loop(move |ui| {
                        let opened = drx_platform::open_url(&url);
                        ui.set_toast(
                            if opened {
                                "Подтвердите вход на странице Last.fm в браузере"
                            } else {
                                "Не открылся браузер"
                            }
                            .into(),
                        );
                    });
                    let done = app2.lastfm_finish(&token).await;
                    let app3 = app2.clone();
                    let _ = ui_w.upgrade_in_event_loop(move |ui| {
                        ui.set_toast(
                            match done {
                                Ok(name) => format!("Last.fm: вы вошли как {name}"),
                                Err(e) => format!("Last.fm: {e}"),
                            }
                            .into(),
                        );
                        fill_flags(&ui, &app3);
                    });
                });
            }
        }
        drx_app::content::AUDIO_QUALITY_KEY => {
            if let Some((v, _)) = drx_app::content::QUALITIES.get(i) {
                let _ = app.set_pref(key, PrefValue::String((*v).into()));
                app.apply_content_prefs(drx_platform::user_locale());
            }
        }
        crate::discord_ui::TYPE_KEY => {
            if let Some((v, _, _)) = crate::discord_ui::TYPES.get(i) {
                let _ = app.set_pref(key, PrefValue::String((*v).into()));
                crate::discord_ui::refresh(app);
            }
        }
        "autoeq" => {
            if let Some(path) =
                drx_platform::pick_file("Профиль AutoEq", "AutoEq (ParametricEQ.txt)", "*.txt")
            {
                match app.import_autoeq(&path) {
                    Ok(name) => ui.set_toast(format!("Эквалайзер: {name}").into()),
                    Err(e) => ui.set_toast(format!("Не получилось: {e}").into()),
                }
                crate::sound_ui::fill(ui, app);
            }
        }
        k if k.starts_with("src:") => {
            let id = &k[4..];
            // The chips shown: [on/off, up?, down?] — up is missing for the first, down for the last.
            let order = app.source_order();
            let at = order.iter().position(|s| s.0 == id).unwrap_or(0);
            let mut acts = vec!["toggle"];
            if at > 0 {
                acts.push("up");
            }
            if at + 1 < order.len() {
                acts.push("down");
            }
            match acts.get(i).copied() {
                Some("toggle") => {
                    let on = order.get(at).is_some_and(|s| s.2);
                    // At least one source stays on (otherwise nothing could play).
                    if on
                        && !order
                            .iter()
                            .any(|s| s.0 != id && s.2 && (s.0 != "VK" || app.has_vk()))
                    {
                        ui.set_toast("Хотя бы один источник должен остаться включённым".into());
                    } else {
                        app.set_source_on(id, !on);
                    }
                }
                Some("up") => app.move_source(id, -1),
                Some("down") => app.move_source(id, 1),
                _ => {}
            }
        }
        "privacy:now" | "privacy:history" => {
            if let (Some(f), Some((a, _))) = (app.friends(), AUDIENCES.get(i)) {
                let mut p = f.privacy();
                if key == "privacy:now" {
                    p.now = *a;
                } else {
                    p.history = *a;
                }
                app.set_privacy(p);
            }
        }
        _ => {}
    }
    fill_flags(ui, app);
}

pub fn wire(ui: &MainWindow, app: &App) {
    {
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        ui.on_set_settings_flag(move |key, on| {
            if let Some(ui) = ui_w.upgrade() {
                set_flag(&ui, &app2, &key, on);
            }
        });
    }
    let g = ui.global::<crate::SettingsUi>();
    let weak = ui.as_weak();
    g.on_find(move |query| {
        if let Some(ui) = weak.upgrade() {
            find(&ui, &query);
        }
    });
    {
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        g.on_set_flag(move |key, on| {
            if let Some(ui) = ui_w.upgrade() {
                set_flag(&ui, &app2, &key, on);
            }
        });
    }
    let (app2, ui_w) = (app.clone(), ui.as_weak());
    g.on_pick(move |key, i| {
        if let Some(ui) = ui_w.upgrade() {
            pick(&ui, &app2, &key, i.max(0) as usize);
        }
    });
}

/// The hotkey rows: each action's combination and how it works now.
pub fn fill_hotkeys(ui: &MainWindow, app: &App) {
    use crate::hotkeys;
    let global = crate::os::hotkeys_on(app);
    let rows: Vec<crate::HotkeyRow> = hotkeys::ACTIONS
        .iter()
        .map(|(id, _, label, _)| {
            let combo = hotkeys::combo_of(app, *id);
            let taken = global && hotkeys::is_taken(*id);
            let note = match &combo {
                None => "выключено",
                Some(_) if taken => "сочетание занято другой программой — выберите другое",
                Some(_) if global => "работает везде",
                Some(_) => "работает в окне приложения",
            };
            crate::HotkeyRow {
                id: *id as i32,
                label: (*label).into(),
                combo: combo
                    .as_ref()
                    .map(hotkeys::label)
                    .unwrap_or_default()
                    .into(),
                note: note.into(),
                is_default: hotkeys::is_default(app, *id),
                taken,
            }
        })
        .collect();
    ui.set_hotkey_rows(ModelRc::new(VecModel::from(rows)));
}

/// Re-applies the theme from the settings (after a theme or day/night change).
pub fn apply_theme(ui: &MainWindow, app: &App) {
    let day = crate::themes::current_day(app);
    crate::themes::apply(ui, &crate::themes::current_theme_id(app), day);
    ui.set_day_theme(day);
}

#[cfg(test)]
mod settings_search_tests {
    use super::*;

    #[test]
    fn finds_section_links() {
        for (raw, expected) in [
            ("эквалайзер", 1),
            ("equalizer", 1),
            ("перенос", 5),
            ("transfer", 5),
            ("  горячие   клавиши ", 6),
            ("keyboard shortcuts", 6),
            ("ТЁМНАЯ", 0),
        ] {
            let query = drx_app::fold(raw);
            assert!(
                matching_tabs(&query).any(|(tab, _, _)| tab == expected),
                "{raw}"
            );
        }
    }

    #[test]
    fn matches_control_headers() {
        for (header, raw) in [
            ("Источники", "источник"),
            ("LAST.FM", " last   fm "),
            ("LAST.FM", "lastfm"),
            ("DISCORD", "discord"),
            ("DISCORD", "дискорд"),
        ] {
            let mut text = String::new();
            append_search_text(&mut text, header);
            append_search_text(&mut text, section_keywords(header));
            assert!(search_matches(&drx_app::fold(raw), &text), "{raw}");
            assert!(!search_matches(&drx_app::fold("   "), &text));
            assert!(!search_matches(&drx_app::fold("discord lastfm"), &text));
        }
    }
}
