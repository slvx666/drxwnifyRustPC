//! Source lookup only lives as long as its dialog. A late reply cannot replace
//! a newer track, even after closing and reopening the same menu.
use crate::{MainWindow, VersionItem, VersionsUi};
use drx_app::App;
use drx_app::playback::AudioVersion;
use slint::{ComponentHandle, ModelRc, VecModel};
use std::cell::RefCell;

#[derive(Default)]
struct State {
    ticket: u64,
    track: String,
    choices: Vec<AudioVersion>,
    lookup: Option<tokio::task::JoinHandle<()>>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

fn reset(ui: &MainWindow) -> u64 {
    let v = ui.global::<VersionsUi>();
    v.set_visible(false);
    v.set_loading(false);
    v.set_saving(false);
    v.set_choices(ModelRc::default());
    v.set_error("".into());
    STATE.with_borrow_mut(|s| {
        if let Some(task) = s.lookup.take() {
            task.abort();
        }
        *s = State {
            ticket: s.ticket.wrapping_add(1),
            ..Default::default()
        };
        s.ticket
    })
}

pub fn open(ui: &MainWindow, app: &App, track: String) {
    let ticket = reset(ui);
    let g = ui.global::<VersionsUi>();
    g.set_offline(app.is_downloaded(&track));
    g.set_loading(true);
    g.set_visible(true);
    let (weak, worker, id) = (ui.as_weak(), app.clone(), track.clone());
    let lookup = app.runtime().spawn(async move {
        let result = worker.audio_versions(&id).await;
        let _ = weak.upgrade_in_event_loop(move |ui| {
            if STATE.with_borrow(|s| s.ticket != ticket) {
                return;
            }
            let g = ui.global::<VersionsUi>();
            g.set_loading(false);
            match result {
                Err(e) => g.set_error(e.to_string().into()),
                Ok(choices) => {
                    let rows = choices
                        .iter()
                        .map(|m| {
                            let secs = m.duration_ms() / 1000;
                            let detail = if secs > 0 {
                                format!("{} · {}:{:02}", m.artist(), secs / 60, secs % 60)
                            } else {
                                m.artist().to_owned()
                            };
                            VersionItem {
                                source: m.provider().into(),
                                title: m.title().into(),
                                detail: detail.into(),
                                pinned: m.pinned(),
                            }
                        })
                        .collect::<Vec<_>>();
                    STATE.with_borrow_mut(|s| s.choices = choices);
                    g.set_choices(ModelRc::new(VecModel::from(rows)));
                }
            }
        });
    });
    STATE.with_borrow_mut(|s| {
        s.track = track;
        s.lookup = Some(lookup);
    });
}

pub fn wire(ui: &MainWindow, app: &App) {
    let weak = ui.as_weak();
    ui.global::<VersionsUi>().on_close(move || {
        if let Some(ui) = weak.upgrade()
            && !ui.global::<VersionsUi>().get_saving()
        {
            reset(&ui);
        }
    });
    let (weak, worker) = (ui.as_weak(), app.clone());
    ui.global::<VersionsUi>().on_select(move |i| {
        let Some(ui) = weak.upgrade() else { return };
        let g = ui.global::<VersionsUi>();
        if !g.get_visible() || g.get_saving() {
            return;
        }
        let Some((ticket, id, choice)) = STATE.with_borrow_mut(|s| {
            let choice = match i {
                -1 => None,
                _ => Some(s.choices.get(usize::try_from(i).ok()?)?.clone()),
            };
            if let Some(task) = s.lookup.take() {
                task.abort();
            }
            s.ticket = s.ticket.wrapping_add(1);
            Some((s.ticket, s.track.clone(), choice))
        }) else {
            return;
        };
        let text = choice.as_ref().map_or_else(
            || "Включён автоматический подбор".to_owned(),
            |v| format!("Выбран источник · {}", v.provider()),
        );
        g.set_saving(true);
        g.set_loading(false);
        let (weak, w) = (ui.as_weak(), worker.clone());
        worker.runtime().spawn(async move {
            let r = w.choose_audio_version(&id, choice).await;
            let _ = weak.upgrade_in_event_loop(move |ui| {
                if STATE.with_borrow(|s| s.ticket != ticket) {
                    return;
                }
                match r {
                    Ok(()) => {
                        reset(&ui);
                        ui.set_toast(text.into());
                    }
                    Err(e) => {
                        let g = ui.global::<VersionsUi>();
                        g.set_saving(false);
                        g.set_error(e.to_string().into());
                    }
                }
            });
        });
    });
}
