use super::*;
use crate::{EditionProfile, ListSpec};
use drx_core::{keys::vk::USER_ID, paths::Profile, shared_prefs::SpValue};

// Database row, current playback id, saved VK id (if any), newest first.
type Entry = (&'static str, &'static str, Option<&'static str>);
const MUSIC: Entry = ("otherSong01", "otherSong01", None);

fn seed(app: &App, entries: &'static [Entry]) {
    app.set_pref(USER_ID, PrefValue::String("27".into()))
        .unwrap();
    app.store().call_blocking(move |c| {
        for (i, &(row, _, saved)) in entries.iter().enumerate() {
            c.execute("INSERT INTO song(id,title,duration,liked,likedDate,totalPlayTime,playbackPosition)
                       VALUES (?1,?1,180,1,?2,456,78)",rusqlite::params![row,100-i as i64])?;
            if row.len()==11 && let Some(id)=saved {
                c.execute("INSERT INTO spotify_match(spotifyId,youtubeId,title,artist,matchScore,cachedAt,isManualOverride)
                           VALUES (?1,?2,'Song','Artist',1,123,1)",[id,row])?;
            }
        }
        Ok(())
    }).unwrap();
}

// Listed rows and visible hearts are deliberately separate. An owned copy
// can have a heart without adding a second copy to either list.
fn check(app: &App, entries: &'static [Entry], visible: &[bool], listed: &[usize]) {
    assert_eq!(entries.len(), visible.len());
    let rows = listed.iter().map(|&i| entries[i].0).collect::<Vec<_>>();
    let saved = listed
        .iter()
        .filter_map(|&i| entries[i].2)
        .collect::<Vec<_>>();
    app.runtime().block_on(async {
        let tracks = app.saved_vk_tracks().await.unwrap();
        assert_eq!(
            tracks
                .iter()
                .map(|p| p.track.id.as_str())
                .collect::<Vec<_>>(),
            saved
        );
        let handle = app.open_list(ListSpec::LikedSongs);
        assert_eq!(app.list_len(handle).await.unwrap(), rows.len());
        let liked = app.list_rows(handle, 0..entries.len()).await.unwrap();
        app.close_list(handle);
        assert_eq!(
            liked.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            rows
        );
        assert!(liked.iter().all(|r| r.liked));
        for (e, &on) in entries.iter().zip(visible) {
            assert_eq!(app.is_track_liked(e.1).await, on, "{}", e.1);
        }
        assert_eq!(
            app.liked_flags(entries.iter().map(|e| e.1.to_owned()).collect())
                .await,
            visible
        );
    });
    app.store()
        .call_blocking(move |c| {
            assert_eq!(
                c.query_row("SELECT count(*) FROM song", [], |r| r.get::<_, i64>(0))?,
                entries.len() as i64
            );
            for (i, e) in entries.iter().enumerate() {
                let state: (bool, i64, i64, i64) = c.query_row(
                    "SELECT liked,likedDate,totalPlayTime,playbackPosition FROM song WHERE id=?1",
                    [e.0],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )?;
                assert_eq!(state, (true, 100 - i as i64, 456, 78));
            }
            Ok(())
        })
        .unwrap();
}

#[test]
fn rotated_key_and_saved_copy_share_one_reversible_exclusion() {
    const SONGS: &[Entry] = &[
        (
            "mappedVid01",
            "src:VK:-47_81_new",
            Some("src:VK:-47_81_old"),
        ),
        (
            "mfb:src:VK:27_33_k",
            "src:VK:27_33_changed",
            Some("src:VK:27_33_k"),
        ),
        MUSIC,
    ];
    let dir = tempfile::tempdir().unwrap();
    let app = App::start(Profile::at(dir.path()), EditionProfile::mini()).unwrap();
    seed(&app, SONGS);
    app.edit_shared_prefs("vk_saved_tracks", |p| {
        p.values
            .insert("-47_81_old".into(), SpValue::String("27_33_k".into()));
    });
    app.update_vk_visibility().unwrap();
    check(&app, SONGS, &[true; 3], &[0, 2]);
    app.apply_vk_heart(SONGS[1].1, "Song", false).unwrap();
    check(&app, SONGS, &[false, false, true], &[2]);
    app.set_show_removed_vk(true).unwrap();
    check(&app, SONGS, &[true; 3], &[0, 2]);
    app.set_show_removed_vk(false).unwrap();
    check(&app, SONGS, &[false, false, true], &[2]);
    app.restore_vk_exclusion("v1:27:-47_81").unwrap();
    check(&app, SONGS, &[true; 3], &[0, 2]);
}

#[test]
fn switching_accounts_respects_legacy_and_explicit_owners_even_when_showing_removed() {
    const SONGS: &[Entry] = &[
        ("src:VK:-10_5", "src:VK:-10_5", Some("src:VK:-10_5")),
        ("mfb:src:VK:72_6", "src:VK:72_6", Some("src:VK:72_6")),
        MUSIC,
    ];
    let dir = tempfile::tempdir().unwrap();
    let app = App::start(Profile::at(dir.path()), EditionProfile::mini()).unwrap();
    seed(&app, SONGS);
    app.edit_shared_prefs("like_owners", |p| {
        for (key, value) in [
            ("__vk_default_owner", "VK@27"),
            (SONGS[0].0, "VK"),
            (SONGS[1].0, "VK@72"),
        ] {
            p.values.insert(key.into(), SpValue::String(value.into()));
        }
    });
    app.update_vk_visibility().unwrap();
    check(&app, SONGS, &[true, false, true], &[0, 2]);
    app.set_show_removed_vk(true).unwrap();
    check(&app, SONGS, &[true, false, true], &[0, 2]);
    app.set_pref(USER_ID, PrefValue::String("72".into()))
        .unwrap();
    app.update_vk_visibility().unwrap();
    check(&app, SONGS, &[false, true, true], &[1, 2]);
    app.set_pref(USER_ID, PrefValue::String("27".into()))
        .unwrap();
    app.update_vk_visibility().unwrap();
    check(&app, SONGS, &[true, false, true], &[0, 2]);
}
