//! Preview on a worker. Replace the profile only during a clean start, after the old
//! process has closed every connection (including friends, queue, and downloads).
use crate::{MainWindow, RestoreUi, VkHiddenItem};
use drx_app::{App, BackupPreview, Command, ListSpec, RestoreChoices};
use drx_core::paths::Profile;
use slint::{ComponentHandle, ModelRc, VecModel};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};

struct Pending {
    path: PathBuf,
    stamp: String,
    preview: BackupPreview,
}

thread_local! {
    static PENDING: RefCell<Option<Pending>> = const { RefCell::new(None) };
    static SNAPSHOT: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    static TICKET: Cell<u64> = const { Cell::new(0) };
    static EXCLUSIONS_READ: Cell<u64> = const { Cell::new(0) };
    // A rapid second click replaces the queued policy, never a write in progress.
    static POLICY: Cell<Option<(bool,bool)>> = const { Cell::new(None) };
    static RESTART: RefCell<Option<std::process::Child>> = const { RefCell::new(None) };
}

fn stamp(path: &Path) -> std::io::Result<String> {
    let m = path.metadata()?;
    Ok(format!(
        "{}-{}",
        m.len(),
        m.modified()?
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ))
}

pub struct Resume {
    pub pid: u32,
    path: PathBuf,
    stamp: String,
    options: RestoreChoices,
}

impl Resume {
    pub fn from_args(args: &[String]) -> Option<Self> {
        let [_, flag, pid, path, stamp, main, saved, show] = args else {
            return None;
        };
        if flag != "--restore-selected"
            || !matches!(main.as_str(), "SPOTIFY" | "YANDEX" | "VK" | "LOCAL")
            || !matches!(saved.as_str(), "0" | "1")
            || !matches!(show.as_str(), "0" | "1")
            || path.is_empty()
            || stamp.is_empty()
        {
            return None;
        }
        Some(Self {
            pid: pid.parse().ok()?,
            path: path.into(),
            stamp: stamp.clone(),
            options: RestoreChoices {
                main: (main != "LOCAL").then(|| main.clone()),
                saved_vk_only: saved == "1",
                show_removed_vk: show == "1",
            },
        })
    }
    pub fn apply(self, profile: &Profile) -> Result<(), String> {
        if stamp(&self.path).ok().as_ref() != Some(&self.stamp) {
            return Err("Файл изменился после проверки. Выберите копию ещё раз.".into());
        }
        App::restore_profile(profile, &self.path, &self.options).map_err(|e| e.to_string())
    }
}

pub fn finish_restart() {
    RESTART.with_borrow_mut(|restart| {
        restart.take();
    });
}

fn restart(ui: &MainWindow, pending: Pending) -> Result<(), String> {
    let g = ui.global::<RestoreUi>();
    let main = pending
        .preview
        .accounts
        .choices()
        .nth(g.get_selected().max(0) as usize)
        .map(|p| p.0)
        .unwrap_or("LOCAL");
    if stamp(&pending.path).ok().as_ref() != Some(&pending.stamp) {
        return Err("Файл изменился после проверки. Выберите копию ещё раз.".into());
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let child = std::process::Command::new(exe)
        .arg("--restore-selected")
        .arg(std::process::id().to_string())
        .arg(pending.path)
        .arg(pending.stamp)
        .arg(main)
        .arg(if g.get_saved_only() { "1" } else { "0" })
        .arg(if g.get_skip_removed() { "0" } else { "1" })
        .stdin(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    RESTART.with_borrow_mut(|slot| *slot = Some(child));
    g.set_phase(3);
    slint::quit_event_loop().map_err(|e| e.to_string())
}

pub fn failed(ui: &MainWindow, message: String) {
    let g = ui.global::<RestoreUi>();
    g.set_error(message.chars().take(360).collect::<String>().into());
    g.set_phase(4);
}

fn present(ui: &MainWindow, pending: Pending) {
    let g = ui.global::<RestoreUi>();
    let pv = &pending.preview;
    let selected = pv
        .accounts
        .choices()
        .position(|(key, _)| Some(key) == pv.choices.main.as_deref())
        .unwrap_or_default();
    g.set_selected(selected as i32);
    g.set_accounts(ModelRc::new(VecModel::from(
        pv.accounts
            .choices()
            .map(|(_, label)| label.into())
            .collect::<Vec<_>>(),
    )));
    g.set_summary(
        format!(
            "Треков — {}    ·    Плейлистов — {}",
            pv.songs, pv.playlists
        )
        .into(),
    );
    g.set_has_settings(pv.has_settings);
    g.set_relogin_youtube(pv.accounts.youtube.is_some());
    g.set_rollback(
        pending
            .path
            .extension()
            .is_some_and(|s| s.eq_ignore_ascii_case("dpapi")),
    );
    g.set_has_vk(pv.accounts.vk.is_some());
    g.set_saved_count(pv.saved_vk as i32);
    g.set_removed_count(pv.excluded_vk as i32);
    g.set_has_list(pv.has_exclusion_list);
    g.set_saved_only(pv.choices.saved_vk_only);
    g.set_skip_removed(!pv.choices.show_removed_vk);
    PENDING.with_borrow_mut(|slot| *slot = Some(pending));
    g.set_phase(2);
}

fn inspect(ui: &MainWindow, app: &App, path: PathBuf) {
    let weak = ui.as_weak();
    ui.global::<RestoreUi>().set_phase(1);
    let id = TICKET.with(|t| {
        t.set(t.get() + 1);
        t.get()
    });
    let worker = app.clone();
    app.runtime().spawn(async move {
        let result = async {
            let stamp = stamp(&path).map_err(|e| e.to_string())?;
            let preview = worker
                .preview_backup(path.clone())
                .await
                .map_err(|e| e.to_string())?;
            Ok::<_, String>(Pending {
                path,
                stamp,
                preview,
            })
        }
        .await;
        let _ = weak.upgrade_in_event_loop(move |ui| {
            if TICKET.get() != id {
                return;
            }
            match result {
                Ok(pending) => present(&ui, pending),
                Err(message) => failed(&ui, message),
            }
        });
    });
}

fn latest_snapshot(dir: &Path) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter(|f| f.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|f| {
            let name = f.file_name();
            let stamp = name
                .to_str()?
                .strip_prefix("before-import-")?
                .strip_suffix(".backup.dpapi")?
                .parse::<u128>()
                .ok()?;
            Some((stamp, f.path()))
        })
        .max_by_key(|(stamp, _)| *stamp)
        .map(|(_, p)| p)
}

pub fn refresh_exclusions(ui: &MainWindow, app: &App) {
    let g = ui.global::<RestoreUi>();
    let ticket = EXCLUSIONS_READ.get().wrapping_add(1);
    EXCLUSIONS_READ.set(ticket);
    let (saved, skip) = POLICY
        .get()
        .unwrap_or_else(|| (app.vk_saved_only(), !app.show_removed_vk()));
    g.set_only_saved_pref(saved);
    g.set_ignore_removed_pref(skip);
    let weak = ui.as_weak();
    let worker = app.clone();
    app.runtime().spawn_blocking(move || {
        let snapshot = latest_snapshot(&worker.profile().snapshots_dir());
        let items = worker.vk_exclusions().map(|x| {
            let mut rows: Vec<_> = x.entries().map(|(k, v)| (k.clone(), v.clone())).collect();
            rows.sort_by_cached_key(|(_, label)| label.to_lowercase());
            rows
        });
        let _ = weak.upgrade_in_event_loop(move |ui| {
            if EXCLUSIONS_READ.get() != ticket {
                return;
            }
            let g = ui.global::<RestoreUi>();
            g.set_has_snapshot(snapshot.is_some());
            SNAPSHOT.with_borrow_mut(|s| *s = snapshot);
            match items {
                Ok(items) => g.set_excluded(ModelRc::new(VecModel::from(
                    items
                        .into_iter()
                        .map(|(key, label)| VkHiddenItem {
                            key: key.into(),
                            label: label.into(),
                        })
                        .collect::<Vec<_>>(),
                ))),
                Err(_) => ui.set_toast("Не удалось прочитать исключения ВКонтакте".into()),
            }
        });
    });
}

fn refresh_vk(ui: &MainWindow, app: &App) {
    refresh_exclusions(ui, app);
    crate::nav::reload_if(ui, app, &ListSpec::VkMyMusic);
    crate::nav::reload_if(ui, app, &ListSpec::LikedSongs);
    crate::likes_ui::now_changed(ui, app, ui.get_now_id().to_string());
}

fn save_policy(ui: &MainWindow, app: &App, desired: (bool, bool)) {
    let (w, worker) = (ui.as_weak(), app.clone());
    app.runtime().spawn_blocking(move || {
        let (saved, skip) = desired;
        let result = worker
            .set_vk_saved_only(saved)
            .and_then(|_| worker.set_show_removed_vk(!skip));
        let _ = w.upgrade_in_event_loop(move |ui| {
            if let Some(newer) = POLICY.get().filter(|v| *v != desired) {
                save_policy(&ui, &worker, newer);
                return;
            }
            POLICY.set(None);
            if result.is_err() {
                ui.set_toast("Не удалось сохранить настройки ВКонтакте".into());
            }
            refresh_vk(&ui, &worker);
        });
    });
}

pub fn wire(ui: &MainWindow, app: &App) {
    let (a, w) = (app.clone(), ui.as_weak());
    ui.on_import_backup(move || {
        let Some(ui) = w.upgrade() else { return };
        if ui.global::<RestoreUi>().get_phase() != 0 {
            return;
        }
        if let Some(path) = rfd::FileDialog::new()
            .set_title("Резервная копия Drxwnify")
            .add_filter("Резервная копия", &["backup", "zip", "dpapi"])
            .pick_file()
        {
            inspect(&ui, &a, path);
        }
    });
    let g = ui.global::<RestoreUi>();
    let w = ui.as_weak();
    let app_for_snapshot = app.clone();
    g.on_previous(move || {
        let Some(ui) = w.upgrade() else { return };
        if ui.global::<RestoreUi>().get_phase() != 0 {
            return;
        }
        if let Some(path) = SNAPSHOT.with_borrow(Clone::clone) {
            inspect(&ui, &app_for_snapshot, path);
        }
    });
    let w = ui.as_weak();
    g.on_cancel(move || {
        let Some(ui) = w.upgrade() else { return };
        let g = ui.global::<RestoreUi>();
        if g.get_phase() == 3 {
            return;
        }
        TICKET.with(|t| t.set(t.get() + 1));
        PENDING.with_borrow_mut(|slot| {
            slot.take();
        });
        g.set_phase(0);
        ui.invoke_return_focus();
    });
    let w = ui.as_weak();
    g.on_confirm(move || {
        let Some(ui) = w.upgrade() else { return };
        if ui.global::<RestoreUi>().get_phase() != 2 {
            return;
        }
        if let Some(pending) = PENDING.with_borrow_mut(Option::take)
            && let Err(e) = restart(&ui, pending)
        {
            failed(&ui, e);
        }
    });
    let (a, w) = (app.clone(), ui.as_weak());
    g.on_export_backup(move || {
        let Some(ui) = w.upgrade() else { return };
        if ui.global::<RestoreUi>().get_exporting() {
            return;
        }
        let Some(path) = rfd::FileDialog::new()
            .set_title("Сохранить резервную копию")
            .add_filter("Резервная копия", &["backup"])
            .set_file_name("Drxwnify.backup")
            .save_file()
        else {
            return;
        };
        ui.global::<RestoreUi>().set_exporting(true);
        let (worker, w) = (a.clone(), w.clone());
        a.runtime().spawn(async move {
            let result = worker.run(Command::CreateBackup { path }).await;
            let _ = w.upgrade_in_event_loop(move |ui| {
                ui.global::<RestoreUi>().set_exporting(false);
                ui.set_toast(match result {
                    Ok(_) => "Резервная копия сохранена".into(),
                    Err(e) => format!("Не удалось сохранить копию. {e}").into(),
                });
            });
        });
    });
    let (a, w) = (app.clone(), ui.as_weak());
    g.on_open_data(move || {
        if let Some(ui) = w.upgrade() {
            refresh_exclusions(&ui, &a);
        }
    });
    let (a, w) = (app.clone(), ui.as_weak());
    g.on_change_policy(move |saved, skip| {
        let Some(ui) = w.upgrade() else { return };
        let g = ui.global::<RestoreUi>();
        g.set_only_saved_pref(saved);
        g.set_ignore_removed_pref(skip);
        if POLICY.replace(Some((saved, skip))).is_none() {
            save_policy(&ui, &a, (saved, skip));
        }
    });
    let (a, w) = (app.clone(), ui.as_weak());
    g.on_restore_one(move |key| {
        let (worker, w) = (a.clone(), w.clone());
        a.runtime().spawn_blocking(move || {
            let result = worker.restore_vk_exclusion(key.as_str());
            let _ = w.upgrade_in_event_loop(move |ui| {
                if result.is_ok() {
                    refresh_vk(&ui, &worker);
                    ui.set_toast("Трек разрешён при следующем обновлении ВК".into());
                } else {
                    ui.set_toast("Не удалось изменить исключения".into());
                }
            });
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn restart_preserves_account_and_rejects_malformed_switches() {
        let mut args = [
            "mini",
            "--restore-selected",
            "99",
            "backup.zip",
            "1-12",
            "VK",
            "1",
            "0",
        ]
        .map(String::from);
        let resume = Resume::from_args(&args).unwrap();
        assert_eq!(resume.options.main.as_deref(), Some("VK"));
        assert!(resume.options.saved_vk_only);
        assert!(!resume.options.show_removed_vk);
        for i in [2, 3, 4, 5, 6, 7] {
            let field = std::mem::take(&mut args[i]);
            assert!(Resume::from_args(&args).is_none());
            args[i] = field;
        }
    }

    #[test]
    fn only_complete_named_snapshots_are_offered_for_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let latest = dir.path().join("before-import-102.backup.dpapi");
        for name in [
            "before-import-9.backup.dpapi",
            "before-import-102.backup.dpapi",
            "before-import-900.backup.dpapi.tmp",
            "before-import-x.backup.dpapi",
            "example.dpapi",
        ] {
            std::fs::write(dir.path().join(name), b"test").unwrap();
        }
        std::fs::create_dir(dir.path().join("before-import-700.backup.dpapi")).unwrap();
        assert_eq!(latest_snapshot(dir.path()), Some(latest));
    }
}
