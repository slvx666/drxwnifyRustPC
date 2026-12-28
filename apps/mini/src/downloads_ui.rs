//! Downloads in Mini: the top bar's download button opens the list of downloaded tracks, a label beside it shows
//! the queue while it runs; the downloads page lists active, queued, and failed jobs with cancel/retry controls;
//! «Скачать» / «Отменить загрузку» in the track menu and «Скачать все треки» on a page fill the queue.

use crate::{DownloadJob, DownloadsUi, MainWindow};
use drx_app::downloads::DownloadStatus;
use drx_app::{App, ListSpec};
use slint::{ComponentHandle, ModelRc, VecModel};

pub fn wire(ui: &MainWindow, app: &App) {
    app.load_downloads();
    {
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        ui.on_open_downloads(move || {
            if let Some(ui) = ui_w.upgrade() {
                crate::nav::go_downloads(&ui, &app2);
            }
        });
    }
    // Cancel and retry callbacks from DownloadTasks (empty id = all).
    {
        let g = ui.global::<DownloadsUi>();
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        g.on_cancel(move |id| {
            let id = id.as_str();
            let n = if id.is_empty() {
                app2.cancel_all_downloads()
            } else {
                usize::from(app2.cancel_download(id))
            };
            if n > 0
                && let Some(ui) = ui_w.upgrade()
            {
                ui.set_toast(
                    if id.is_empty() {
                        format!("Отменено: {}", crate::nav::tracks_word(n))
                    } else {
                        "Загрузка отменена".to_string()
                    }
                    .into(),
                );
            }
        });
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        g.on_retry(move |id| {
            let id = id.as_str();
            let n = if id.is_empty() {
                app2.retry_downloads()
            } else {
                usize::from(app2.retry_download(id))
            };
            if n > 0
                && let Some(ui) = ui_w.upgrade()
            {
                ui.set_toast(
                    if id.is_empty() {
                        format!("Повтор: {}", crate::nav::tracks_word(n))
                    } else {
                        "Повторяю загрузку".to_string()
                    }
                    .into(),
                );
            }
        });
    }
    // The queue: «2 · 45%» (or «2» before percent is known) beside the button, job rows on the downloads page, and a word when it is done.
    {
        let (app2, ui_w) = (app.clone(), ui.as_weak());
        app.runtime().spawn(async move {
            let mut rx = app2.download_progress();
            let mut was_busy = false;
            let mut last_jobs_rev: Option<u64> = None;
            let mut last_label = String::new();
            let mut last_pct: i32 = 0;
            let mut last_queued: i32 = 0;
            let mut last_failed: i32 = 0;
            loop {
                let (pct, label, queued, failed, jobs_rev, jobs, toast) = {
                    let p = rx.borrow_and_update();
                    let busy = p.queued > 0;
                    let (pct, label) = if busy {
                        format_progress_label(p.queued, p.fraction)
                    } else {
                        (0, String::new())
                    };
                    let queued = p.queued.min(i32::MAX as usize) as i32;
                    let failed = p.failed_count.min(i32::MAX as usize) as i32;
                    let jobs = (last_jobs_rev != Some(p.jobs_rev)).then(|| p.jobs.clone());
                    let jobs_rev = p.jobs_rev;
                    let finished = was_busy && !busy;
                    let toast = finish_toast(finished, p.done, p.failed, p.cancelled);
                    was_busy = busy;
                    (pct, label, queued, failed, jobs_rev, jobs, toast)
                };
                let label_changed = label != last_label;
                let pct_changed = pct != last_pct;
                let queued_changed = queued != last_queued;
                let failed_changed = failed != last_failed;
                let initial_empty = last_jobs_rev.is_none()
                    && jobs.as_ref().is_some_and(Vec::is_empty)
                    && !label_changed
                    && !pct_changed
                    && !queued_changed
                    && !failed_changed
                    && toast.is_none();
                if initial_empty {
                    last_jobs_rev = Some(jobs_rev);
                } else if jobs.is_some()
                    || label_changed
                    || pct_changed
                    || queued_changed
                    || failed_changed
                    || toast.is_some()
                {
                    last_jobs_rev = Some(jobs_rev);
                    last_label = label.clone();
                    last_pct = pct;
                    last_queued = queued;
                    last_failed = failed;
                    if ui_w
                        .upgrade_in_event_loop(move |ui| {
                            if label_changed {
                                ui.set_downloads_label(label.into());
                            }
                            let g = ui.global::<DownloadsUi>();
                            if queued_changed {
                                g.set_queued(queued);
                            }
                            if failed_changed {
                                g.set_failed(failed);
                            }
                            if pct_changed {
                                g.set_percent(pct);
                            }
                            if let Some(jobs) = jobs {
                                let rows: Vec<DownloadJob> = jobs
                                    .into_iter()
                                    .map(|j| DownloadJob {
                                        active: j.status == DownloadStatus::Active,
                                        failed: j.status == DownloadStatus::Failed,
                                        id: j.id.into(),
                                        label: j.label.into(),
                                        detail: j.detail.into(),
                                    })
                                    .collect();
                                g.set_jobs(ModelRc::new(VecModel::from(rows)));
                            }
                            if let Some(msg) = toast {
                                ui.set_toast(msg.into());
                            }
                        })
                        .is_err()
                    {
                        return;
                    }
                }
                if rx.changed().await.is_err() {
                    return;
                }
            }
        });
    }
    // A download finished or went: the downloads page (if open) shows the new list.
    let (app2, ui_w) = (app.clone(), ui.as_weak());
    app.runtime().spawn(async move {
        let mut rx = app2.downloads_version();
        while rx.changed().await.is_ok() {
            let app3 = app2.clone();
            if ui_w
                .upgrade_in_event_loop(move |ui| {
                    crate::nav::reload_if(&ui, &app3, &ListSpec::Downloads);
                    // On the downloads page, reload_if triggers load_remote -> apply_header with fresh counts.
                    if ui.get_view_kind() != "ЗАГРУЗКИ" {
                        crate::nav::refresh_download_badges(&ui, &app3);
                    }
                    crate::artist_view::refresh_discography_downloads(&ui, &app3);
                    crate::friends_view::refresh_downloads(&ui, &app3);
                })
                .is_err()
            {
                return;
            }
        }
    });
}

fn format_progress_label(queued: usize, fraction: f32) -> (i32, String) {
    let pct = if fraction.is_finite() {
        (fraction.clamp(0.0, 1.0) * 100.0).round() as i32
    } else {
        0
    };
    let label = if pct > 0 {
        format!("{queued} · {pct}%")
    } else {
        queued.to_string()
    };
    (pct, label)
}

fn finish_toast(finished: bool, done: usize, failed: usize, cancelled: usize) -> Option<String> {
    if !finished {
        return None;
    }
    match (done, failed, cancelled) {
        (0, 0, _) => None,
        (d, 0, 0) => Some(format!("Скачано: {d}")),
        (d, 0, c) => Some(format!("Скачано: {d}, отменено: {c}")),
        (0, f, 0) => Some(format!("Не скачалось: {f}")),
        (0, f, c) => Some(format!("Не скачалось: {f}, отменено: {c}")),
        (d, f, 0) => Some(format!("Скачано: {d}, не скачалось: {f}")),
        (d, f, c) => Some(format!("Скачано: {d}, не скачалось: {f}, отменено: {c}")),
    }
}

/// «Скачать» / «Отменить загрузку» / «Удалить из загрузок» from the track menu.
pub fn act(ui: &MainWindow, app: &App, action: &str, id: &str) {
    if action == "undownload" {
        app.delete_download(id);
        ui.set_toast("Удалено из загрузок".into());
        return;
    }
    if action == "cancel-download" {
        if app.cancel_download(id) {
            ui.set_toast("Загрузка отменена".into());
        } else {
            ui.set_toast("Трек уже не скачивается".into());
        }
        return;
    }
    if id.strip_prefix("mfb:").unwrap_or(id).starts_with("local:") {
        ui.set_toast("Файл уже на компьютере".into());
        return;
    }
    if app.is_downloaded(id) {
        ui.set_toast("Уже скачан".into());
        return;
    }
    if app.is_downloading(id) {
        ui.set_toast("Уже в очереди".into());
        return;
    }
    let Some(t) = app.runtime().block_on(app.known_track(id)) else {
        return;
    };
    let title = t.title.clone();
    if app.download_tracks(vec![t]) > 0 {
        ui.set_toast(format!("Скачиваю: {title}").into());
    } else {
        ui.set_toast("Не удалось добавить в очередь".into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_label_hides_zero_and_handles_nan() {
        assert_eq!(format_progress_label(2, 0.0), (0, "2".into()));
        assert_eq!(format_progress_label(2, f32::NAN), (0, "2".into()));
        assert_eq!(format_progress_label(2, 0.454), (45, "2 · 45%".into()));
        assert_eq!(format_progress_label(1, 2.0), (100, "1 · 100%".into()));
    }

    #[test]
    fn finish_toast_covers_cancelled_and_failed_outcomes() {
        assert_eq!(finish_toast(false, 1, 0, 0), None);
        assert_eq!(finish_toast(true, 0, 0, 2), None);
        assert_eq!(finish_toast(true, 3, 0, 0).as_deref(), Some("Скачано: 3"));
        assert_eq!(
            finish_toast(true, 2, 0, 1).as_deref(),
            Some("Скачано: 2, отменено: 1")
        );
        assert_eq!(
            finish_toast(true, 0, 1, 0).as_deref(),
            Some("Не скачалось: 1")
        );
        assert_eq!(
            finish_toast(true, 0, 1, 2).as_deref(),
            Some("Не скачалось: 1, отменено: 2")
        );
        assert_eq!(
            finish_toast(true, 2, 1, 0).as_deref(),
            Some("Скачано: 2, не скачалось: 1")
        );
        assert_eq!(
            finish_toast(true, 2, 1, 3).as_deref(),
            Some("Скачано: 2, не скачалось: 1, отменено: 3")
        );
    }
}
