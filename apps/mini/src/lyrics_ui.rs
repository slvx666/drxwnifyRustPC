//! The lyrics view (the player bar's microphone): every line of the playing track's lyrics; synced ones follow the
//! song (a click on a line seeks there). The right panel's «ТЕКСТ» shows the sung line and the next one.

use crate::{LyricLine, LyricsPrefs, MainWindow};
use drx_app::App;
use drx_core::prefs::PrefValue;
use drx_lyrics::Lyrics;
use slint::{ComponentHandle, ModelRc, VecModel};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

const PREF_SIZE: &str = "lyricsTextSize";
const PREF_ALIGN: &str = "lyricsTextPosition";
const PREF_SEEK: &str = "lyricsClick";

fn clamp_size(size: i32) -> i32 {
    size.clamp(12, 48)
}

fn align_from_str(s: &str) -> i32 {
    match s.trim().to_ascii_uppercase().as_str() {
        "LEFT" => 0,
        "RIGHT" => 2,
        _ => 1,
    }
}

fn align_to_str(align: i32) -> &'static str {
    match align {
        0 => "LEFT",
        2 => "RIGHT",
        _ => "CENTER",
    }
}

fn normalize_align(align: i32) -> i32 {
    match align {
        0 => 0,
        2 => 2,
        _ => 1,
    }
}

fn load_prefs(app: &App) -> (i32, i32, bool) {
    let size = app
        .pref_f32(PREF_SIZE)
        .filter(|v| v.is_finite())
        .map(|v| clamp_size(v.round() as i32))
        .unwrap_or(24);
    let align = app
        .pref_string(PREF_ALIGN)
        .map(|s| align_from_str(&s))
        .unwrap_or(1);
    let seek = app.pref_bool(PREF_SEEK).unwrap_or(true);
    (size, align, seek)
}

thread_local! {
    /// The lyrics on screen and the track they belong to, with when it started (for «still looking»).
    static SHOWN: RefCell<(Option<Arc<Lyrics>>, String, std::time::Instant)> =
        RefCell::new((None, String::new(), std::time::Instant::now()));
}

fn set_lines(ui: &MainWindow, lyrics: Option<&Lyrics>) {
    let (lines, synced): (Vec<LyricLine>, bool) = match lyrics {
        Some(Lyrics::Synced(ls)) => (
            ls.iter()
                .map(|l| LyricLine {
                    text: l.text.clone().into(),
                    time_ms: l.time_ms.min(i32::MAX as u64) as i32,
                })
                .collect(),
            true,
        ),
        Some(Lyrics::Plain(text)) => (
            text.lines()
                .map(|t| LyricLine {
                    text: t.trim().into(),
                    time_ms: 0,
                })
                .collect(),
            false,
        ),
        None => (Vec::new(), false),
    };
    ui.set_lyrics_synced(synced);
    ui.set_lyrics_current(-1);
    ui.set_lyrics_lines(ModelRc::new(VecModel::from(lines)));
}

/// The sung line now: the lyrics view's highlight and the right panel's two lines.
fn tick(ui: &MainWindow, app: &App) {
    let (lyrics, track, since) = SHOWN.with(|s| s.borrow().clone());
    match lyrics.as_deref() {
        Some(l @ Lyrics::Synced(lines)) => {
            let ms = (app.clock().position_s * 1000.0).max(0.0) as u64;
            let cur = l.line_at(ms);
            let i = cur.map_or(-1, |i| i as i32);
            if ui.get_lyrics_current() != i {
                ui.set_lyrics_current(i);
            }
            let now = cur
                .and_then(|i| lines.get(i))
                .map(|l| l.text.as_str())
                .unwrap_or("");
            let next = lines
                .get(cur.map_or(0, |i| i + 1))
                .map(|l| l.text.as_str())
                .unwrap_or("");
            if ui.get_lyric_now() != now {
                ui.set_lyric_now(now.into());
            }
            if ui.get_lyric_next() != next {
                ui.set_lyric_next(next.into());
            }
        }
        Some(Lyrics::Plain(_)) => {}
        None => {
            let status = if track.is_empty() {
                "Ничего не играет"
            } else if since.elapsed().as_secs() < 8 {
                "Ищу текст…"
            } else {
                "Для этого трека текста не нашлось"
            };
            if ui.get_lyrics_status() != status {
                ui.set_lyrics_status(status.into());
            }
        }
    }
}

pub fn wire(ui: &MainWindow, app: &App) {
    let (init_size, init_align, init_seek) = load_prefs(app);
    {
        let g = ui.global::<LyricsPrefs>();
        g.set_size(init_size);
        g.set_align(init_align);
        g.set_seek(init_seek);
    }
    let state = Rc::new(Cell::new((init_size, init_align, init_seek)));
    {
        let (app2, ui_w, state) = (app.clone(), ui.as_weak(), state.clone());
        ui.global::<LyricsPrefs>()
            .on_change(move |size, align, seek| {
                let size = clamp_size(size);
                let align = normalize_align(align);
                let (prev_size, prev_align, prev_seek) = state.get();
                if let Some(ui) = ui_w.upgrade() {
                    let g = ui.global::<LyricsPrefs>();
                    if g.get_size() != size {
                        g.set_size(size);
                    }
                    if g.get_align() != align {
                        g.set_align(align);
                    }
                    if g.get_seek() != seek {
                        g.set_seek(seek);
                    }
                }
                if size != prev_size {
                    let _ = app2.set_pref(PREF_SIZE, PrefValue::Float(size as f32));
                }
                if align != prev_align {
                    let _ =
                        app2.set_pref(PREF_ALIGN, PrefValue::String(align_to_str(align).into()));
                }
                if seek != prev_seek {
                    let _ = app2.set_pref(PREF_SEEK, PrefValue::Bool(seek));
                }
                state.set((size, align, seek));
            });
    }
    {
        let (app2, state) = (app.clone(), state);
        ui.on_lyrics_seek(move |ms| {
            if !state.get().2 {
                return;
            }
            app2.seek(f64::from(ms.max(0)) / 1000.0);
        });
    }
    {
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        ui.on_lyrics_toggled(move || {
            if let Some(ui) = ui_w.upgrade() {
                tick(&ui, &app2);
            }
        });
    }
    // New lyrics (or a new track): the lines change.
    let (app2, ui_w) = (app.clone(), ui.as_weak());
    app.runtime().spawn(async move {
        let mut rx = app2.now_playing();
        let mut last: (Option<usize>, String) = (None, String::new());
        loop {
            let (lyrics, track) = {
                let n = rx.borrow_and_update();
                (
                    n.lyrics.clone(),
                    n.track.as_ref().map(|t| t.id.clone()).unwrap_or_default(),
                )
            };
            let key = (
                lyrics.as_ref().map(|l| Arc::as_ptr(l) as usize),
                track.clone(),
            );
            if key == last {
                // Play/pause: the line timer runs only while it has something to follow.
                let (app3, ui_w3) = (app2.clone(), ui_w.clone());
                let _ = ui_w3.upgrade_in_event_loop(move |ui| update_timer(&ui, &app3));
            } else {
                let new_track = key.1 != last.1;
                last = key;
                let app3 = app2.clone();
                let _ = ui_w.upgrade_in_event_loop(move |ui| {
                    SHOWN.with(|s| {
                        let mut s = s.borrow_mut();
                        let since = if new_track {
                            std::time::Instant::now()
                        } else {
                            s.2
                        };
                        *s = (lyrics.clone(), track, since);
                    });
                    set_lines(&ui, lyrics.as_deref());
                    update_timer(&ui, &app3);
                });
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    });
}

thread_local! {
    static TIMER: slint::Timer = slint::Timer::default();
}

/// The sung line, five times a second (a scan of a few dozen lines), but only while synced lyrics play or the
/// lyrics are still being looked for; otherwise nothing wakes the window.
fn update_timer(ui: &MainWindow, app: &App) {
    let (lyrics, track, since) = SHOWN.with(|s| s.borrow().clone());
    let run = match lyrics.as_deref() {
        Some(Lyrics::Synced(_)) => app.clock().playing,
        Some(Lyrics::Plain(_)) => false,
        None => !track.is_empty() && since.elapsed().as_secs() < 9,
    };
    tick(ui, app);
    TIMER.with(|t| {
        if !run {
            t.stop();
        } else if !t.running() {
            let (app, ui_w) = (app.clone(), ui.as_weak());
            t.start(
                slint::TimerMode::Repeated,
                std::time::Duration::from_millis(200),
                move || {
                    if let Some(ui) = ui_w.upgrade() {
                        tick(&ui, &app);
                        // Done looking: stop (the status line has its final words).
                        let done = SHOWN.with(|s| {
                            let s = s.borrow();
                            s.0.is_none() && (s.1.is_empty() || s.2.elapsed().as_secs() >= 9)
                        });
                        if done {
                            TIMER.with(|t| t.stop());
                        }
                    }
                },
            );
        }
    });
}
