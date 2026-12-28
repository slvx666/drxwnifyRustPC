//! The same explicit VK exclusions as on Android. A saved-only view is offline, and
//! reading the live account never changes the snapshot or marks missing rows as removed.
use crate::{App, AppError, AppResult, Playable, SongRow, lists, playable_of};
use drx_core::prefs::PrefValue;
use drx_core::shared_prefs::SharedPrefs;
use drx_core::vk_exclusions::{self as vk, Exclusions};
use std::collections::HashSet;

impl App {
    /// The stored likes also appear on the general "Liked" page. Filter
    /// already-liked duplicates without rewriting a single imported song row.
    /// The table only lives on Mini's connection. On a clean profile it is empty.
    pub(crate) fn update_vk_visibility(&self) -> AppResult<()> {
        if self.edition().edition != crate::Edition::Mini {
            return Ok(());
        }
        let _one = self.inner.shared_lock.lock().expect("shared prefs lock");
        let owners = self.shared("like_owners");
        let prefs = self.prefs_now();
        let tag = vk::owner_tag(&prefs);
        let groups = vk::copy_groups(&self.shared(vk::COPIES), &prefs);
        let exclude = if self.show_removed_vk() {
            None
        } else {
            // The VK page reports corrupt XML. The rest of the library can still open.
            self.vk_file()
                .ok()
                .map(|p| Exclusions::read(&p, &prefs))
                .filter(|x| x.count() > 0)
                .map(|x| x.with_groups(&groups))
        };
        let scoped = owners.values.values().any(|v|matches!(v,drx_core::shared_prefs::SpValue::String(s) if s.starts_with("VK@") && *s!=tag));
        self.store().call_blocking(move |c| {
            let tx = c.transaction()?;
            tx.execute_batch("CREATE TEMP TABLE IF NOT EXISTS mini_hidden_likes(id TEXT PRIMARY KEY) WITHOUT ROWID;
                              DELETE FROM mini_hidden_likes;
                              CREATE TEMP TABLE IF NOT EXISTS mini_vk_liked_groups(id TEXT PRIMARY KEY, track TEXT NOT NULL) WITHOUT ROWID;
                              DELETE FROM mini_vk_liked_groups;")?;
            if scoped || exclude.is_some() || !groups.is_empty() {
                let mut insert = tx.prepare("INSERT OR IGNORE INTO mini_hidden_likes(id) VALUES(?1)")?;
                let mut group = tx.prepare("INSERT INTO mini_vk_liked_groups(id,track) VALUES(?1,?2)")?;
                let mut st=tx.prepare(vk::SAVED_VK)?;
                let mut rows=st.query([])?;
                while let Some(row)=rows.next()? {
                    let Some(id) = row.get::<_,Option<String>>(1)? else {continue;};
                    let song=row.get::<_,String>(0)?;
                    let other = owners.get_str(&song).is_some_and(|s|s=="VK" || s.starts_with("VK@"))
                        && !vk::belongs_to(&owners,&song,&tag);
                    if other || exclude.as_ref().is_some_and(|x| x.contains(&id)) {
                        insert.execute([song])?;
                    } else if !groups.is_empty() && let Some(base) = vk::base(&id)
                        && let Some(key) = groups.get(&base) {
                        // Only the list is grouped. Each physical row keeps its own
                        // heart and playback history, including after switching accounts.
                        group.execute([song, format!("src:VK:{key}")])?;
                    }
                }
            }
            tx.commit()?;
            Ok(())
        })?;
        Ok(())
    }

    pub fn vk_saved_only(&self) -> bool {
        self.pref_bool(vk::ONLY_SAVED).unwrap_or(false)
    }
    pub fn show_removed_vk(&self) -> bool {
        self.pref_bool(vk::SHOW_REMOVED).unwrap_or(false)
    }

    pub fn set_vk_saved_only(&self, on: bool) -> AppResult<()> {
        if on == self.vk_saved_only() {
            return Ok(());
        }
        self.set_pref(vk::ONLY_SAVED, PrefValue::Bool(on))?;
        let _ = self.inner.events.send(crate::AppEvent::LibraryChanged);
        Ok(())
    }
    pub fn set_show_removed_vk(&self, on: bool) -> AppResult<()> {
        if on == self.show_removed_vk() {
            return Ok(());
        }
        self.set_pref(vk::SHOW_REMOVED, PrefValue::Bool(on))?;
        self.update_vk_visibility()?;
        let _ = self.inner.events.send(crate::AppEvent::LibraryChanged);
        Ok(())
    }

    fn vk_file(&self) -> AppResult<SharedPrefs> {
        let path = self.profile().shared_prefs(vk::FILE);
        match std::fs::read_to_string(path) {
            Ok(raw) => Ok(SharedPrefs::parse(&raw)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(SharedPrefs::default()),
            Err(e) => Err(AppError::Other(e.to_string())),
        }
    }

    pub fn vk_exclusions(&self) -> AppResult<Exclusions> {
        let prefs = self.prefs_now();
        let hidden = Exclusions::read(&self.vk_file()?, &prefs);
        if hidden.count() == 0 {
            return Ok(hidden);
        }
        Ok(hidden.with_groups(&vk::copy_groups(&self.shared(vk::COPIES), &prefs)))
    }
    fn edit_exclusions(
        &self,
        edit: impl FnOnce(&Exclusions, &mut SharedPrefs) -> bool,
    ) -> AppResult<()> {
        let _one = self.inner.shared_lock.lock().expect("shared prefs lock");
        let mut sp = self.vk_file()?;
        let view = Exclusions::read(&sp, &self.prefs_now());
        if edit(&view, &mut sp) {
            drx_core::paths::write_atomic(
                &self.profile().shared_prefs(vk::FILE),
                sp.to_xml().as_bytes(),
            )
            .map_err(|e| AppError::Other(e.to_string()))?;
            drop(_one);
            self.update_vk_visibility()?;
            let _ = self.inner.events.send(crate::AppEvent::LibraryChanged);
        }
        Ok(())
    }
    pub fn restore_vk_exclusion(&self, key: &str) -> AppResult<()> {
        self.edit_exclusions(|view, sp| {
            let saved = self.shared("vk_saved_tracks");
            view.restore_with_saved(sp, key, &saved)
        })
    }
    pub(crate) fn note_vk_heart(&self, id: &str, label: &str, liked: bool) -> AppResult<()> {
        if !self.has_vk() || vk::base(id).is_none() {
            return Ok(());
        }
        self.apply_vk_heart(id, label, liked)
    }
    fn apply_vk_heart(&self, id: &str, label: &str, liked: bool) -> AppResult<()> {
        if vk::base(id).is_none() {
            return Ok(());
        }
        self.edit_exclusions(|view, sp| {
            let saved = self.shared("vk_saved_tracks");
            view.on_heart_with_saved(sp, id, label, liked, &saved)
        })
    }

    pub(crate) async fn saved_vk_tracks(&self) -> AppResult<Vec<Playable>> {
        let prefs = self.prefs_now();
        let groups = vk::copy_groups(&self.shared(vk::COPIES), &prefs);
        let exclude = if self.show_removed_vk() {
            None
        } else {
            Some(Exclusions::read(&self.vk_file()?, &prefs).with_groups(&groups))
        };
        let owners = self.shared("like_owners");
        let owner = vk::owner_tag(&prefs);
        Ok(self.store().call(move|c| {
            let sql=format!("SELECT v.vk_id,s.id,s.title,{},s.albumName,s.duration,s.thumbnailUrl,{},s.albumId
                FROM ({}) v JOIN song s ON s.id=v.song_id WHERE v.vk_id IS NOT NULL ORDER BY v.saved_at DESC,s.thumbnailUrl IS NULL,s.id",
                lists::ARTISTS,lists::FIRST_ARTIST,vk::SAVED_VK);
            let mut st=c.prepare(&sql)?;
            let mut seen=HashSet::new();
            let mut result=Vec::new();
            let mut rows=st.query([])?;
            while let Some(r)=rows.next()? {
                let id=r.get::<_,String>(0)?;
                let row=r.get::<_,String>(1)?;
                if !vk::belongs_to(&owners,&row,&owner) { continue; }
                let Some(key)=vk::group_key(&id,&groups) else { continue };
                if !seen.insert(key) || exclude.as_ref().is_some_and(|x| x.contains(&id)) {continue;}
                result.push(playable_of(SongRow {
                    id,title:r.get(2)?,artists:r.get::<_,Option<String>>(3)?.unwrap_or_default(),
                    album:r.get(4)?,duration_s:r.get(5)?,thumbnail:r.get(6)?,liked:true,
                    artist_id:r.get(7)?,album_id:r.get(8)?,plays:None,
                }));
            }
            Ok(result)
        }).await?)
    }
}

#[cfg(test)]
mod visibility_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EditionProfile;
    use drx_core::keys::vk::USER_ID;
    use drx_core::paths::Profile;
    use drx_core::shared_prefs::SpValue;

    #[test]
    fn app_heart_and_restore_use_vk_saved_tracks_and_preserve_other_account() {
        let dir = tempfile::tempdir().unwrap();
        let app = App::start(Profile::at(dir.path()), EditionProfile::mini()).unwrap();
        assert!(!app.has_vk());
        app.set_pref(USER_ID, PrefValue::String("27".into()))
            .unwrap();
        app.edit_shared_prefs("vk_saved_tracks", |p| {
            p.values
                .insert("-47_81_old".into(), SpValue::String("27_33_k".into()));
            p.values
                .insert("-47_81_new".into(), SpValue::String("27_44".into()));
            p.values
                .insert("27_44_x".into(), SpValue::String("72_99".into()));
        });
        let seed = SharedPrefs::parse(
            r#"<map>
                <int name="version" value="1"/>
                <string name="v1:27:-47_81">Orig</string>
                <string name="v1:27:27_33">Copy</string>
                <string name="v1:72:-47_81">Other account</string>
            </map>"#,
        )
        .unwrap();
        drx_core::paths::write_atomic(
            &app.profile().shared_prefs(vk::FILE),
            seed.to_xml().as_bytes(),
        )
        .unwrap();

        app.apply_vk_heart("src:VK:27_33_changed", "Track", false)
            .unwrap();
        let raw_xml = std::fs::read_to_string(app.profile().shared_prefs(vk::FILE)).unwrap();
        for secret in ["_old", "_new", "_k", "_x", "_changed"] {
            assert!(!raw_xml.contains(secret), "{secret}");
        }
        let ex = app.vk_exclusions().unwrap();
        assert_eq!(ex.count(), 1);
        assert!(ex.contains("src:VK:-47_81"));
        assert!(ex.contains("src:VK:27_33"));
        assert!(ex.contains("src:VK:27_44"));
        assert!(!ex.contains("src:VK:72_99"));

        app.restore_vk_exclusion("v1:27:27_44").unwrap();
        assert_eq!(app.vk_exclusions().unwrap().count(), 0);
        assert!(app.vk_file().unwrap().values.contains_key("v1:72:-47_81"));

        // note_vk_heart stays a no-op without a VK account.
        app.note_vk_heart("src:VK:12_7", "No VK", false).unwrap();
        assert_eq!(app.vk_exclusions().unwrap().count(), 0);
    }

    #[test]
    fn restore_vk_exclusion_removes_unmerged_entries_linked_by_saved_tracks() {
        let dir = tempfile::tempdir().unwrap();
        let app = App::start(Profile::at(dir.path()), EditionProfile::mini()).unwrap();
        app.set_pref(USER_ID, PrefValue::String("27".into()))
            .unwrap();
        app.edit_shared_prefs("vk_saved_tracks", |p| {
            p.values
                .insert("-10_5_k1".into(), SpValue::String("27_6_k2".into()));
        });
        let seed = SharedPrefs::parse(
            r#"<map>
                <int name="version" value="1"/>
                <string name="v1:27:-10_5">Orig</string>
                <string name="v1:27:27_6">Copy</string>
                <string name="v1:72:-47_81">Other account</string>
            </map>"#,
        )
        .unwrap();
        drx_core::paths::write_atomic(
            &app.profile().shared_prefs(vk::FILE),
            seed.to_xml().as_bytes(),
        )
        .unwrap();

        app.restore_vk_exclusion("v1:72:-47_81").unwrap();
        assert_eq!(app.vk_exclusions().unwrap().count(), 2);

        app.restore_vk_exclusion("v1:27:27_6").unwrap();
        assert_eq!(app.vk_exclusions().unwrap().count(), 0);
        assert!(app.vk_file().unwrap().values.contains_key("v1:72:-47_81"));
    }
}
