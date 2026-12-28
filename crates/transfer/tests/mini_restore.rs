use drx_core::{
    db, keys,
    paths::Profile,
    prefs::{PrefValue, Prefs},
    secrets::{self, Vault},
    shared_prefs::SharedPrefs,
    vk_exclusions::{self as vk, Exclusions},
};
use drx_transfer::backup::{BackupError, RestoreChoices, create_backup, import_selected, preview};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};
use tempfile::tempdir;

fn source(root: &Path, connected: bool) -> Profile {
    let p = Profile::at(root.join("source"));
    p.ensure_dirs().unwrap();
    let (db, _) = db::open(&p.song_db()).unwrap();
    for (id, liked) in [
        ("ordinary001", true),
        ("src:VK:-47_81_new", true),
        ("mfb:src:VK:-47_81_other", true),
        ("mfb:src:VK:27_33", true),
        ("src:VK:47_81", true),
        ("src:VK:9_15", false),
    ] {
        db.execute("INSERT INTO song(id,title,duration,liked,likedDate,totalPlayTime,playbackPosition) VALUES (?1,'Fixture',180,?2,CASE WHEN ?2 THEN 123 END,456,78)",rusqlite::params![id,liked]).unwrap();
    }
    let mut prefs = Prefs::default();
    prefs.set("fixtureSetting", PrefValue::Bool(true));
    if connected {
        for (key, value) in [
            (keys::spotify::SP_DC, "fixture"),
            (keys::spotify::USERNAME, "listener"),
            (keys::yandex::ACCESS_TOKEN, "fixture"),
            (keys::yandex::USERNAME, "listener2"),
            (keys::vk::ACCESS_TOKEN, "fixture"),
            (keys::vk::USER_ID, "27"),
            (vk::PRIMARY, "SPOTIFY"),
        ] {
            prefs.set(key, PrefValue::String(value.into()));
        }
    }
    fs::write(p.prefs_pb(), prefs.encode()).unwrap();
    p
}

fn archive(p: &Profile, name: &str) -> PathBuf {
    let path = p.root().parent().unwrap().join(name);
    create_backup(p, &path).unwrap();
    path
}
fn settings(p: &Profile) -> Prefs {
    Prefs::decode(&fs::read(p.prefs_pb()).unwrap()).unwrap()
}
fn restore(path: &Path, p: &Profile, choices: &RestoreChoices) {
    import_selected(path, p, &Default::default(), Some(choices)).unwrap();
}
fn add_exclusions(p: &Profile) {
    fs::write(
        p.shared_prefs(vk::FILE),
        r#"<map>
 <int name="version" value="1"/>
 <string name="v1:27:-47_81">Removed</string>
 <string name="alias:v1:27:27_33">v1:27:-47_81</string>
 <string name="v1:72:47_81">Other listener</string>
 </map>"#,
    )
    .unwrap();
}

#[test]
fn vk_primary_survives_export_with_spotify_and_yandex() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let path = archive(&source(root, true), "input.zip");
    let mut choices = preview(&path, root).unwrap().choices;
    assert_eq!(choices.main.as_deref(), Some("SPOTIFY"));
    choices.main = Some("VK".into());
    choices.saved_vk_only = false;
    choices.show_removed_vk = true;
    let target = Profile::at(root.join("target"));
    restore(&path, &target, &choices);
    let prefs = settings(&target);
    assert_eq!(prefs.get_str(vk::PRIMARY), Some("VK"));
    assert_eq!(prefs.get_bool(vk::ONLY_SAVED), Some(false));
    assert_eq!(prefs.get_bool(vk::SHOW_REMOVED), Some(true));
    let after = preview(&archive(&target, "output.zip"), root).unwrap();
    assert_eq!(after.choices.main.as_deref(), Some("VK"));
    assert_eq!(after.accounts.spotify.as_deref(), Some("listener"));
    assert_eq!(after.accounts.yandex.as_deref(), Some("listener2"));
    assert_eq!(after.accounts.vk.as_deref(), Some("27"));
}

#[test]
fn disconnected_profile_restores_without_inventing_an_account() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let path = archive(&source(root, false), "offline.zip");
    let info = preview(&path, root).unwrap();
    assert_eq!(info.accounts.choices().count(), 0);
    assert_eq!(info.choices.main, None);
    assert!(!info.choices.saved_vk_only);
    assert_eq!(info.saved_vk, 0);
    let target = Profile::at(root.join("target"));
    restore(&path, &target, &info.choices);
    let prefs = settings(&target);
    assert_eq!(prefs.get_str(vk::PRIMARY), None);
    assert_eq!(prefs.get_bool(vk::ONLY_SAVED), None);
    assert_eq!(prefs.get_bool("fixtureSetting"), Some(true));
}

fn contents(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(contents(&path));
            files.insert(path, vec![]);
        } else {
            files.insert(path.clone(), fs::read(path).unwrap());
        }
    }
    files
}

#[test]
fn missing_primary_leaves_live_profile_and_staging_unchanged() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let path = archive(&source(root, false), "offline.zip");
    let live = source(&root.join("live"), true);
    add_exclusions(&live);
    let before = contents(live.root());
    let mut choices = preview(&path, root).unwrap().choices;
    choices.main = Some("VK".into());
    assert!(matches!(
        import_selected(&path, &live, &Default::default(), Some(&choices)),
        Err(BackupError::NotABackup(_))
    ));
    assert_eq!(contents(live.root()), before);
}

#[test]
fn repeated_import_replaces_exclusions_and_deduplicates_saved_tracks() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let p = source(root, true);
    let old = archive(&p, "old.zip");
    add_exclusions(&p);
    let new = archive(&p, "new.zip");
    let target = Profile::at(root.join("target"));
    for (path, saved, excluded) in [
        (&old, 3, 0),
        (&old, 3, 0),
        (&new, 1, 1),
        (&new, 1, 1),
        (&old, 3, 0),
    ] {
        let info = preview(path, root).unwrap();
        assert_eq!((info.saved_vk, info.excluded_vk), (saved, excluded));
        assert_eq!(info.has_exclusion_list, excluded != 0);
        assert!(info.choices.saved_vk_only);
        restore(path, &target, &info.choices);
        let after = preview(&archive(&target, "roundtrip.zip"), root).unwrap();
        assert_eq!((after.saved_vk, after.excluded_vk), (saved, excluded));
        assert_eq!(after.has_exclusion_list, excluded != 0);
        assert_eq!(after.songs, 6);
    }
}

#[test]
fn restored_exclusions_follow_access_key_changes_and_copy_but_respect_account() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let p = source(root, true);
    add_exclusions(&p);
    let path = archive(&p, "new.zip");
    let target = Profile::at(root.join("target"));
    restore(&path, &target, &preview(&path, root).unwrap().choices);
    let xml = fs::read_to_string(target.shared_prefs(vk::FILE)).unwrap();
    let sp = SharedPrefs::parse(&xml).unwrap();
    let mut prefs = settings(&target);
    let current = Exclusions::read(&sp, &prefs);
    assert_eq!(current.count(), 1);
    assert!(current.contains("src:VK:-47_81_rotated"));
    assert!(current.contains("mfb:src:VK:27_33_changed"));
    assert!(!current.contains("src:VK:47_81"));
    prefs.set(keys::vk::USER_ID, PrefValue::String("72".into()));
    let other = Exclusions::read(&sp, &prefs);
    assert!(other.contains("src:VK:47_81"));
    assert!(!other.contains("src:VK:-47_81"));
    assert!(!other.contains("src:VK:27_33"));
}

#[test]
fn view_filters_preserve_ordinary_song_state_and_hidden_likes() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let p = source(root, true);
    add_exclusions(&p);
    let path = archive(&p, "new.zip");
    let target = Profile::at(root.join("target"));
    restore(
        &path,
        &target,
        &RestoreChoices {
            main: Some("VK".into()),
            saved_vk_only: true,
            show_removed_vk: false,
        },
    );
    let (db, _) = db::open_read_only(&target.song_db()).unwrap();
    let count:i64=db.query_row("SELECT count(*) FROM song WHERE id='ordinary001' AND title='Fixture' AND liked=1 AND likedDate=123 AND totalPlayTime=456 AND playbackPosition=78",[],|row|row.get(0)).unwrap();
    assert_eq!(count, 1);
    let hidden: i64 = db
        .query_row(
            "SELECT liked FROM song WHERE id='src:VK:-47_81_new'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(hidden, 1);
}

#[test]
fn invalid_database_cleans_preview_and_import_scratch() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let path = root.join("broken.zip");
    {
        use std::io::Write;
        let mut zip = zip::ZipWriter::new(fs::File::create(&path).unwrap());
        zip.start_file("song.db", zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"not a sqlite database").unwrap();
        zip.finish().unwrap();
    }
    let target = source(root, true);
    let before = contents(root);
    assert!(preview(&path, root).is_err());
    assert_eq!(contents(root), before);
    assert!(import_selected(&path, &target, &Default::default(), None).is_err());
    assert_eq!(contents(root), before);
}

fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
    use std::io::Write;
    let mut zip = zip::ZipWriter::new(fs::File::create(path).unwrap());
    let opts = zip::write::SimpleFileOptions::default();
    for &(name, data) in entries {
        zip.start_file(name, opts).unwrap();
        zip.write_all(data).unwrap();
    }
    zip.finish().unwrap();
}

fn sqlite_bytes(root: &Path, name: &str, sql: &str) -> Vec<u8> {
    let path = root.join(name);
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(sql).unwrap();
    drop(conn);
    fs::read(path).unwrap()
}

fn checkpointed_song_db(p: &Profile) -> Vec<u8> {
    let (conn, _) = db::open(&p.song_db()).unwrap();
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .unwrap();
    drop(conn);
    fs::read(p.song_db()).unwrap()
}

fn imported_live(root: &Path) -> Profile {
    let src = source(&root.join("fixture"), true);
    add_exclusions(&src);
    fs::write(src.covers_dir().join("pl1.jpg"), b"cover").unwrap();
    let path = archive(&src, "connected.zip");
    let live = Profile::at(root.join("live"));
    let mut choices = preview(&path, root).unwrap().choices;
    choices.main = Some("VK".into());
    choices.saved_vk_only = false;
    choices.show_removed_vk = true;
    restore(&path, &live, &choices);
    fs::write(live.root().join("home_feed.json"), b"{}").unwrap();
    fs::write(live.root().join("pc_queue.json"), b"[]").unwrap();
    live
}

#[test]
fn repeated_import_replaces_secrets_stale_files_and_keeps_recoverable_snapshot() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let live = imported_live(root);
    let vault = Vault::load(&live).unwrap();
    let prefs = settings(&live);
    assert_eq!(prefs.get_str(keys::vk::ACCESS_TOKEN), None);
    assert_eq!(prefs.get_str(keys::vk::USER_ID), Some("27"));
    assert_eq!(vault.pref(keys::vk::ACCESS_TOKEN), Some("fixture"));
    assert!(live.covers_dir().join("pl1.jpg").exists());

    let offline = archive(&source(&root.join("offline"), false), "offline.zip");
    let info = preview(&offline, root).unwrap();
    let report =
        import_selected(&offline, &live, &Default::default(), Some(&info.choices)).unwrap();
    let snap = report
        .snapshot
        .expect("expected snapshot of previous profile");
    assert!(snap.exists());

    let vault = Vault::load(&live).unwrap();
    assert_eq!(vault.pref(keys::vk::ACCESS_TOKEN), None);
    assert_eq!(vault.pref(keys::spotify::SP_DC), None);
    assert_eq!(vault.pref(keys::yandex::ACCESS_TOKEN), None);
    let prefs = settings(&live);
    assert_eq!(prefs.get_str(vk::PRIMARY), None);
    assert_eq!(prefs.get_bool(vk::ONLY_SAVED), None);
    assert_eq!(prefs.get_bool(vk::SHOW_REMOVED), None);
    assert!(!live.shared_prefs(vk::FILE).exists());
    assert!(!live.covers_dir().join("pl1.jpg").exists());
    assert!(!live.root().join("home_feed.json").exists());
    assert!(!live.root().join("pc_queue.json").exists());

    let exported = archive(&live, "offline-after.zip");
    let after = preview(&exported, root).unwrap();
    assert_eq!(after.accounts.vk, None);
    assert_eq!(after.accounts.spotify, None);
    assert_eq!(after.accounts.yandex, None);
    assert_eq!((after.saved_vk, after.excluded_vk), (0, 0));
    assert!(!after.has_exclusion_list);

    let protected = preview(&snap, root).unwrap();
    assert_eq!(protected.accounts.vk.as_deref(), Some("27"));
    assert!(protected.choices.show_removed_vk);
    assert!(!protected.choices.saved_vk_only);
    let rollback = Profile::at(root.join("rollback"));
    import_selected(
        &snap,
        &rollback,
        &Default::default(),
        Some(&protected.choices),
    )
    .unwrap();
    assert_eq!(
        Vault::load(&rollback).unwrap().pref(keys::vk::ACCESS_TOKEN),
        Some("fixture")
    );
    assert!(settings(&rollback).get_bool(vk::SHOW_REMOVED).unwrap());
    assert!(rollback.covers_dir().join("pl1.jpg").is_file());
    let recovered = root.join("recovered.zip");
    fs::write(
        &recovered,
        secrets::unprotect_bytes(&fs::read(&snap).unwrap()).unwrap(),
    )
    .unwrap();
    let prev = preview(&recovered, root).unwrap();
    assert_eq!(prev.accounts.vk.as_deref(), Some("27"));
    assert_eq!(prev.accounts.spotify.as_deref(), Some("listener"));
    assert_eq!(prev.accounts.yandex.as_deref(), Some("listener2"));
    assert_eq!((prev.saved_vk, prev.excluded_vk), (1, 1));
    assert!(prev.has_exclusion_list);
    assert_eq!(prev.choices.main.as_deref(), Some("VK"));
    assert!(!prev.choices.saved_vk_only);
}

#[test]
fn vk_preview_and_reimport_respect_like_owners_and_manual_matches() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let p = source(root, true);
    {
        let (conn, _) = db::open(&p.song_db()).unwrap();
        for id in ["ytSong00001", "src:VK:200_1", "src:VK:300_1"] {
            conn.execute(
                "INSERT INTO song(id,title,duration,liked,likedDate,totalPlayTime,playbackPosition) VALUES (?1,'Fixture',180,1,123,456,78)",
                rusqlite::params![id],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO spotify_match(spotifyId,youtubeId,title,artist,matchScore,cachedAt,isManualOverride) VALUES ('src:VK:100_1_high','ytSong00001','Fixture','Fixture',0.99,1,0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO spotify_match(spotifyId,youtubeId,title,artist,matchScore,cachedAt,isManualOverride) VALUES ('src:VK:100_2_manual','ytSong00001','Fixture','Fixture',0.10,1,1)",
            [],
        )
        .unwrap();
    }
    fs::write(
        p.shared_prefs("like_owners"),
        r#"<map>
 <string name="__vk_default_owner">VK@72</string>
 <string name="src:VK:-47_81_new">VK@72</string>
 <string name="mfb:src:VK:-47_81_other">VK@27</string>
 <string name="mfb:src:VK:27_33">VK</string>
 <string name="src:VK:47_81">VK@72</string>
 <string name="ytSong00001">VK@27</string>
 <string name="src:VK:300_1">VK</string>
</map>"#,
    )
    .unwrap();
    fs::write(
        p.shared_prefs(vk::FILE),
        r#"<map>
 <int name="version" value="1"/>
 <string name="v1:27:-47_81">Removed</string>
 <string name="alias:v1:27:27_33">v1:27:-47_81</string>
 <string name="v1:27:100_1">Higher score</string>
 <string name="v1:72:47_81">Other listener</string>
</map>"#,
    )
    .unwrap();
    let mut prefs27 = settings(&p);
    prefs27.set(keys::vk::ACCESS_TOKEN, PrefValue::String("tok27".into()));
    fs::write(p.prefs_pb(), prefs27.encode()).unwrap();
    let vk27 = archive(&p, "vk27.zip");

    let mut prefs72 = prefs27;
    prefs72.set(keys::vk::ACCESS_TOKEN, PrefValue::String("tok72".into()));
    prefs72.set(keys::vk::USER_ID, PrefValue::String("72".into()));
    fs::write(p.prefs_pb(), prefs72.encode()).unwrap();
    let vk72 = archive(&p, "vk72.zip");

    let pv27 = preview(&vk27, root).unwrap();
    assert_eq!(pv27.accounts.vk.as_deref(), Some("27"));
    // 100_2 (manual override beats excluded 100_1) + 200_1 (no owner row).
    assert_eq!((pv27.saved_vk, pv27.excluded_vk), (2, 2));

    let pv72 = preview(&vk72, root).unwrap();
    assert_eq!(pv72.accounts.vk.as_deref(), Some("72"));
    // -47_81 (VK@72) + 27_33 and 300_1 (legacy VK via __vk_default_owner) + 200_1 (no owner row).
    assert_eq!((pv72.saved_vk, pv72.excluded_vk), (4, 1));

    let target = Profile::at(root.join("target"));
    restore(&vk27, &target, &pv27.choices);
    assert_eq!(
        Vault::load(&target).unwrap().pref(keys::vk::ACCESS_TOKEN),
        Some("tok27")
    );
    let report = import_selected(&vk72, &target, &Default::default(), Some(&pv72.choices)).unwrap();
    assert!(report.snapshot.unwrap().exists());
    assert_eq!(settings(&target).get_str(keys::vk::USER_ID), Some("72"));
    assert_eq!(
        Vault::load(&target).unwrap().pref(keys::vk::ACCESS_TOKEN),
        Some("tok72")
    );
    let sp =
        SharedPrefs::parse(&fs::read_to_string(target.shared_prefs(vk::FILE)).unwrap()).unwrap();
    let ex = Exclusions::read(&sp, &settings(&target));
    assert!(ex.contains("src:VK:47_81"));
    assert!(!ex.contains("src:VK:-47_81"));
    assert!(!ex.contains("src:VK:100_1"));
}

#[test]
fn vk_account_edge_cases_handle_empty_token_and_missing_user_id() {
    let dir = tempdir().unwrap();
    let root = dir.path();

    // Empty VK token disables VK even if user ID and primary source still point to VK.
    let no_token = source(&root.join("no_token"), true);
    let mut prefs = settings(&no_token);
    prefs.set(keys::vk::ACCESS_TOKEN, PrefValue::String(String::new()));
    prefs.set(vk::PRIMARY, PrefValue::String("VK".into()));
    fs::write(no_token.prefs_pb(), prefs.encode()).unwrap();
    let no_token_zip = archive(&no_token, "no_token.zip");
    let info = preview(&no_token_zip, root).unwrap();
    assert_eq!(info.accounts.vk, None);
    assert_eq!(info.choices.main.as_deref(), Some("SPOTIFY"));
    assert_eq!(info.saved_vk, 0);
    assert!(!info.choices.saved_vk_only);
    let target = Profile::at(root.join("target_no_token"));
    restore(&no_token_zip, &target, &info.choices);
    let saved = settings(&target);
    assert_eq!(saved.get_str(vk::PRIMARY), Some("SPOTIFY"));
    assert_eq!(saved.get_bool(vk::ONLY_SAVED), None);
    assert_eq!(saved.get_bool(vk::SHOW_REMOVED), None);

    // Non-empty VK token without user ID falls back to label "VK" and local exclusion scope.
    let no_uid = source(&root.join("no_uid"), false);
    let mut prefs = settings(&no_uid);
    prefs.set(keys::vk::ACCESS_TOKEN, PrefValue::String("tok".into()));
    prefs.set(vk::PRIMARY, PrefValue::String("SPOTIFY".into()));
    fs::write(no_uid.prefs_pb(), prefs.encode()).unwrap();
    fs::write(
        no_uid.shared_prefs(vk::FILE),
        r#"<map>
 <int name="version" value="1"/>
 <string name="v1:27:-47_81">Other scope</string>
 <string name="v1:local:47_81">Local removal</string>
</map>"#,
    )
    .unwrap();
    let no_uid_zip = archive(&no_uid, "no_uid.zip");
    let info = preview(&no_uid_zip, root).unwrap();
    assert_eq!(info.accounts.vk.as_deref(), Some("VK"));
    assert_eq!(info.choices.main.as_deref(), Some("VK"));
    assert_eq!((info.saved_vk, info.excluded_vk), (2, 1));
    assert!(info.has_exclusion_list);
    assert!(info.choices.saved_vk_only);
}

#[test]
fn archive_without_prefs_imports_empty_settings_and_keeps_snapshot() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let live = imported_live(root);
    let src = source(&root.join("minimal"), false);
    let song_db = checkpointed_song_db(&src);
    let minimal = root.join("minimal.zip");
    write_zip(&minimal, &[("song.db", &song_db)]);

    let info = preview(&minimal, root).unwrap();
    assert_eq!(info.songs, 6);
    assert_eq!(info.accounts.choices().count(), 0);
    assert_eq!((info.saved_vk, info.excluded_vk), (0, 0));
    assert!(!info.has_exclusion_list);
    assert_eq!(info.choices.main, None);
    assert!(!info.choices.saved_vk_only);

    let report =
        import_selected(&minimal, &live, &Default::default(), Some(&info.choices)).unwrap();
    assert!(report.snapshot.unwrap().exists());
    assert!(settings(&live).values.is_empty());
    let vault = Vault::load(&live).unwrap();
    assert_eq!(vault.pref(keys::vk::ACCESS_TOKEN), None);
    assert_eq!(vault.pref(keys::spotify::SP_DC), None);
    assert!(!live.shared_prefs(vk::FILE).exists());
    let (conn, _) = db::open_read_only(&live.song_db()).unwrap();
    let songs: i64 = conn
        .query_row("SELECT count(*) FROM song", [], |r| r.get(0))
        .unwrap();
    assert_eq!(songs, 6);
}

#[test]
fn incomplete_archives_and_bad_schema_preserve_live_profile() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let live = imported_live(root);
    let before = contents(live.root());
    let scratch = root.join("scratch");
    fs::create_dir_all(&scratch).unwrap();

    let no_db = root.join("no_db.zip");
    write_zip(
        &no_db,
        &[
            ("settings.preferences_pb", &Prefs::default().encode()),
            (
                "shared_prefs/vk_library_exclusions.xml",
                br#"<map><int name="version" value="1"/></map>"#,
            ),
        ],
    );
    let empty_db = root.join("empty_db.zip");
    write_zip(&empty_db, &[("song.db", b"")]);
    let old_db = root.join("old_db.zip");
    let old_bytes = sqlite_bytes(
        root,
        "old.db",
        "PRAGMA user_version = 39; CREATE TABLE t(x INTEGER);",
    );
    write_zip(&old_db, &[("song.db", &old_bytes)]);
    let new_db = root.join("new_db.zip");
    let new_bytes = sqlite_bytes(
        root,
        "new.db",
        "PRAGMA user_version = 41; CREATE TABLE t(x INTEGER);",
    );
    write_zip(&new_db, &[("song.db", &new_bytes)]);
    let missing_tables = root.join("missing_tables.zip");
    let missing_bytes = sqlite_bytes(
        root,
        "missing.db",
        &format!(
            "PRAGMA user_version = {}; CREATE TABLE room_master_table (id INTEGER PRIMARY KEY, identity_hash TEXT); INSERT INTO room_master_table VALUES (42, '{}');",
            db::ROOM_VERSION,
            db::ROOM_IDENTITY_HASH
        ),
    );
    write_zip(&missing_tables, &[("song.db", &missing_bytes)]);

    for path in [&no_db, &empty_db] {
        assert!(matches!(
            preview(path, &scratch),
            Err(BackupError::NotABackup(_))
        ));
        assert!(matches!(
            import_selected(path, &live, &Default::default(), None),
            Err(BackupError::NotABackup(_))
        ));
    }
    assert!(matches!(
        preview(&old_db, &scratch),
        Err(BackupError::TooOld(39))
    ));
    assert!(matches!(
        import_selected(&old_db, &live, &Default::default(), None),
        Err(BackupError::TooOld(39))
    ));
    assert!(matches!(
        preview(&new_db, &scratch),
        Err(BackupError::TooNew(41))
    ));
    assert!(matches!(
        import_selected(&new_db, &live, &Default::default(), None),
        Err(BackupError::TooNew(41))
    ));
    assert!(matches!(
        preview(&missing_tables, &scratch),
        Err(BackupError::Db(_))
    ));
    assert!(matches!(
        import_selected(&missing_tables, &live, &Default::default(), None),
        Err(BackupError::Db(_))
    ));

    assert_eq!(contents(live.root()), before);
    assert!(contents(&scratch).is_empty());
}

#[test]
fn corrupt_prefs_or_shared_prefs_preserve_live_profile_and_clean_scratch() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let live = imported_live(root);
    let before = contents(live.root());
    let scratch = root.join("scratch");
    fs::create_dir_all(&scratch).unwrap();

    let src = source(&root.join("valid"), true);
    let song_db = checkpointed_song_db(&src);
    let valid_prefs = fs::read(src.prefs_pb()).unwrap();

    let cases = [
        (
            "bad_prefs.zip",
            vec![
                ("song.db", song_db.as_slice()),
                ("settings.preferences_pb", b"\x0a\x99".as_slice()),
            ],
            false,
        ),
        (
            "bad_exclusions.zip",
            vec![
                ("song.db", song_db.as_slice()),
                ("settings.preferences_pb", valid_prefs.as_slice()),
                (
                    "shared_prefs/vk_library_exclusions.xml",
                    b"<map><int name=\"version\"".as_slice(),
                ),
            ],
            false,
        ),
        (
            "bad_like_owners.zip",
            vec![
                ("song.db", song_db.as_slice()),
                ("settings.preferences_pb", valid_prefs.as_slice()),
                (
                    "shared_prefs/like_owners.xml",
                    b"<map><string name=\"x\">unterminated".as_slice(),
                ),
            ],
            false,
        ),
        (
            "bad_chat.zip",
            vec![
                ("song.db", song_db.as_slice()),
                ("settings.preferences_pb", valid_prefs.as_slice()),
                (
                    "shared_prefs/chat.xml",
                    b"<map><string name=\"cursor_1\">unterminated".as_slice(),
                ),
            ],
            false,
        ),
    ];

    for (name, entries, preview_ok) in cases {
        let path = root.join(name);
        write_zip(&path, &entries);
        assert_eq!(preview(&path, &scratch).is_ok(), preview_ok, "{name}");
        assert!(
            matches!(
                import_selected(&path, &live, &Default::default(), None),
                Err(BackupError::Core(_))
            ),
            "{name}"
        );
        assert_eq!(contents(live.root()), before, "{name}");
        assert!(contents(&scratch).is_empty(), "{name}");
    }
}

#[test]
fn old_vk_archive_deduplicates_saved_tracks_and_applies_late_copy_exclusions_on_reimport() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let src = source(root, true);
    {
        let (conn, _) = db::open(&src.song_db()).unwrap();
        for id in ["mfb:src:VK:27_44_k", "src:VK:72_99"] {
            conn.execute(
                "INSERT INTO song(id,title,duration,liked,likedDate,totalPlayTime,playbackPosition) VALUES (?1,'Fixture',180,1,123,456,78)",
                rusqlite::params![id],
            )
            .unwrap();
        }
    }
    let mut prefs = settings(&src);
    prefs.remove(vk::ONLY_SAVED);
    prefs.set(vk::SHOW_REMOVED, PrefValue::Bool(true));
    fs::write(src.prefs_pb(), prefs.encode()).unwrap();

    let saved_xml = r#"<map>
 <string name="-47_81_old">27_33_k1</string>
 <string name="27_33_k2">27_44_k3</string>
 <string name="27_33_k4">72_99_k5</string>
 </map>"#;
    let saved_expected = SharedPrefs::parse(saved_xml).unwrap();
    fs::write(src.shared_prefs(vk::COPIES), saved_xml).unwrap();
    let legacy_with_copies = archive(&src, "legacy_with_copies.zip");

    let unaliased_xml = r#"<map>
 <int name="version" value="1"/>
 <string name="v1:27:-47_81">Removed</string>
 </map>"#;
    fs::write(src.shared_prefs(vk::FILE), unaliased_xml).unwrap();
    let unaliased_exclusion = archive(&src, "unaliased_exclusion.zip");

    fs::write(
        src.shared_prefs(vk::FILE),
        r#"<map><int name="version" value="1"/></map>"#,
    )
    .unwrap();
    let empty_exclusion_list = archive(&src, "empty_exclusion_list.zip");

    fs::remove_file(src.shared_prefs(vk::FILE)).unwrap();
    fs::remove_file(src.shared_prefs(vk::COPIES)).unwrap();
    let legacy_no_copies = archive(&src, "legacy_no_copies.zip");

    let target = Profile::at(root.join("target"));

    // 1. Old archive without exclusion XML deduplicates transitive saved copies of account 27 only,
    //    defaults to saved-only, and resets show_removed_vk on external .zip.
    let pv = preview(&legacy_with_copies, root).unwrap();
    assert_eq!((pv.saved_vk, pv.excluded_vk), (3, 0));
    assert!(!pv.has_exclusion_list);
    assert!(pv.choices.saved_vk_only);
    assert!(!pv.choices.show_removed_vk);
    restore(&legacy_with_copies, &target, &pv.choices);
    assert!(!target.shared_prefs(vk::FILE).exists());
    assert_eq!(
        SharedPrefs::parse(&fs::read_to_string(target.shared_prefs(vk::COPIES)).unwrap()).unwrap(),
        saved_expected
    );
    let prefs = settings(&target);
    assert_eq!(prefs.get_bool(vk::ONLY_SAVED), Some(true));
    assert_eq!(prefs.get_bool(vk::SHOW_REMOVED), Some(false));
    let rt = preview(&archive(&target, "step1.zip"), root).unwrap();
    assert_eq!((rt.saved_vk, rt.excluded_vk), (3, 0));
    assert!(!rt.has_exclusion_list);
    assert!(rt.choices.saved_vk_only);
    assert!(!rt.choices.show_removed_vk);
    assert_eq!(rt.songs, 8);

    // 2. Re-import with unaliased exclusion + vk_saved_tracks hides the whole account-27 group
    //    without persisting derived alias entries into vk_library_exclusions.xml.
    let pv = preview(&unaliased_exclusion, root).unwrap();
    assert_eq!((pv.saved_vk, pv.excluded_vk), (2, 1));
    assert!(pv.has_exclusion_list);
    assert!(pv.choices.saved_vk_only);
    assert!(!pv.choices.show_removed_vk);
    restore(&unaliased_exclusion, &target, &pv.choices);
    let sp =
        SharedPrefs::parse(&fs::read_to_string(target.shared_prefs(vk::FILE)).unwrap()).unwrap();
    assert_eq!(sp.values.len(), 2);
    assert_eq!(sp.get_i64("version"), Some(1));
    assert_eq!(sp.get_str("v1:27:-47_81"), Some("Removed"));
    assert!(!sp.values.keys().any(|k| k.starts_with("alias:")));
    let saved =
        SharedPrefs::parse(&fs::read_to_string(target.shared_prefs(vk::COPIES)).unwrap()).unwrap();
    assert_eq!(saved, saved_expected);
    let prefs = settings(&target);
    let ex = Exclusions::read(&sp, &prefs).with_groups(&vk::copy_groups(&saved, &prefs));
    assert_eq!(ex.count(), 1);
    assert!(ex.contains("src:VK:-47_81_rotated"));
    assert!(ex.contains("mfb:src:VK:27_33_rotated"));
    assert!(ex.contains("mfb:src:VK:27_44_rotated"));
    assert!(!ex.contains("src:VK:47_81"));
    assert!(!ex.contains("src:VK:72_99"));
    let rt = preview(&archive(&target, "step2.zip"), root).unwrap();
    assert_eq!((rt.saved_vk, rt.excluded_vk), (2, 1));
    assert!(rt.has_exclusion_list);
    assert!(!rt.choices.show_removed_vk);

    // 3. Empty versioned exclusion list replaces the previous exclusion while keeping has_exclusion_list.
    let pv = preview(&empty_exclusion_list, root).unwrap();
    assert_eq!((pv.saved_vk, pv.excluded_vk), (3, 0));
    assert!(pv.has_exclusion_list);
    assert!(!pv.choices.show_removed_vk);
    restore(&empty_exclusion_list, &target, &pv.choices);
    let empty_sp =
        SharedPrefs::parse(&fs::read_to_string(target.shared_prefs(vk::FILE)).unwrap()).unwrap();
    assert_eq!(empty_sp.get_i64("version"), Some(1));
    assert_eq!(Exclusions::read(&empty_sp, &settings(&target)).count(), 0);
    assert_eq!(
        SharedPrefs::parse(&fs::read_to_string(target.shared_prefs(vk::COPIES)).unwrap()).unwrap(),
        saved_expected
    );

    // 4. Re-importing an old archive without either file clears stale exclusions and copy links.
    let pv = preview(&legacy_no_copies, root).unwrap();
    assert_eq!((pv.saved_vk, pv.excluded_vk), (5, 0));
    assert!(!pv.has_exclusion_list);
    assert!(!pv.choices.show_removed_vk);
    restore(&legacy_no_copies, &target, &pv.choices);
    assert!(!target.shared_prefs(vk::FILE).exists());
    assert!(!target.shared_prefs(vk::COPIES).exists());
    let rt4 = preview(&archive(&target, "step4.zip"), root).unwrap();
    assert_eq!((rt4.saved_vk, rt4.excluded_vk), (5, 0));
    assert!(!rt4.has_exclusion_list);
    assert!(!rt4.choices.show_removed_vk);
}

#[test]
fn external_import_resets_show_removed_and_picks_valid_main_account() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let src = source(&root.join("all"), true);
    let mut prefs = settings(&src);
    prefs.set(vk::PRIMARY, PrefValue::String("VK".into()));
    prefs.set(vk::ONLY_SAVED, PrefValue::Bool(false));
    prefs.set(vk::SHOW_REMOVED, PrefValue::Bool(true));
    fs::write(src.prefs_pb(), prefs.encode()).unwrap();
    fs::write(
        src.shared_prefs(keys::sp::FRIENDS),
        r#"<map><string name="sk">aabb</string><string name="name">listener</string></map>"#,
    )
    .unwrap();
    let all_three = archive(&src, "all_three.zip");

    let pv_all = preview(&all_three, root).unwrap();
    assert_eq!(pv_all.choices.main.as_deref(), Some("VK"));
    assert!(!pv_all.choices.saved_vk_only);
    assert!(!pv_all.choices.show_removed_vk);

    let target = Profile::at(root.join("target"));
    let mut pick_yandex = pv_all.choices.clone();
    pick_yandex.main = Some("YANDEX".into());
    pick_yandex.saved_vk_only = true;
    restore(&all_three, &target, &pick_yandex);

    let saved = settings(&target);
    assert_eq!(saved.get_str(vk::PRIMARY), Some("YANDEX"));
    assert_eq!(saved.get_bool(vk::ONLY_SAVED), Some(true));
    assert_eq!(saved.get_bool(vk::SHOW_REMOVED), Some(false));
    assert_eq!(saved.get_str(keys::spotify::SP_DC), None);
    assert_eq!(saved.get_str(keys::yandex::ACCESS_TOKEN), None);
    assert_eq!(saved.get_str(keys::vk::ACCESS_TOKEN), None);
    let vault = Vault::load(&target).unwrap();
    assert_eq!(vault.pref(keys::spotify::SP_DC), Some("fixture"));
    assert_eq!(vault.pref(keys::yandex::ACCESS_TOKEN), Some("fixture"));
    assert_eq!(vault.pref(keys::vk::ACCESS_TOKEN), Some("fixture"));
    assert_eq!(
        vault.shared(keys::sp::FRIENDS, keys::sp::FRIENDS_SECRET_KEY),
        Some("aabb")
    );
    let friends =
        SharedPrefs::parse(&fs::read_to_string(target.shared_prefs(keys::sp::FRIENDS)).unwrap())
            .unwrap();
    assert_eq!(friends.get_str(keys::sp::FRIENDS_SECRET_KEY), None);
    assert_eq!(friends.get_str("name"), Some("listener"));
    let rt = preview(&archive(&target, "out.zip"), root).unwrap();
    assert_eq!(rt.choices.main.as_deref(), Some("YANDEX"));
    assert!(rt.choices.saved_vk_only);
    assert!(!rt.choices.show_removed_vk);
    assert!(rt.accounts.friends_key);

    // Stale primary pointing at an unlinked Spotify falls back to the first linked account (YANDEX).
    let src_yv = source(&root.join("yv"), true);
    let mut prefs_yv = settings(&src_yv);
    prefs_yv.remove(keys::spotify::SP_DC);
    prefs_yv.set(vk::PRIMARY, PrefValue::String("SPOTIFY".into()));
    prefs_yv.set(vk::SHOW_REMOVED, PrefValue::Bool(true));
    fs::write(src_yv.prefs_pb(), prefs_yv.encode()).unwrap();
    let yandex_vk = archive(&src_yv, "yandex_vk.zip");

    let pv_yv = preview(&yandex_vk, root).unwrap();
    assert_eq!(pv_yv.accounts.spotify, None);
    assert_eq!(pv_yv.accounts.yandex.as_deref(), Some("listener2"));
    assert_eq!(pv_yv.accounts.vk.as_deref(), Some("27"));
    assert_eq!(pv_yv.choices.main.as_deref(), Some("YANDEX"));
    assert!(!pv_yv.choices.show_removed_vk);

    restore(&yandex_vk, &target, &pv_yv.choices);
    let saved_yv = settings(&target);
    assert_eq!(saved_yv.get_str(vk::PRIMARY), Some("YANDEX"));
    assert_eq!(saved_yv.get_bool(vk::SHOW_REMOVED), Some(false));
    let vault_yv = Vault::load(&target).unwrap();
    assert_eq!(vault_yv.pref(keys::spotify::SP_DC), None);
    assert_eq!(vault_yv.pref(keys::yandex::ACCESS_TOKEN), Some("fixture"));
    assert_eq!(vault_yv.pref(keys::vk::ACCESS_TOKEN), Some("fixture"));
}

#[test]
fn snapshot_rollback_into_live_profile_restores_contents_and_saves_reverse_snapshot() {
    let dir = tempdir().unwrap();
    let root = dir.path();

    let orig = source(&root.join("original"), true);
    {
        let (conn, _) = db::open(&orig.song_db()).unwrap();
        conn.execute(
            "INSERT INTO playlist (id, name, createdAt, lastUpdateTime, isEditable, bookmarkedAt, isLocal, isAutoSync, browseId) VALUES ('p_orig','Original',0,0,1,NULL,1,0,NULL)",
            [],
        )
        .unwrap();
    }
    let orig_saved = r#"<map><string name="-47_81_old">27_33_k</string></map>"#;
    let orig_owners = r#"<map><string name="__vk_default_owner">VK@27</string><string name="src:VK:47_81">VK@27</string></map>"#;
    let orig_excl =
        r#"<map><int name="version" value="1"/><string name="v1:27:-47_81">Removed</string></map>"#;
    let orig_friends =
        r#"<map><string name="sk">1122</string><string name="name">me</string></map>"#;
    fs::write(orig.shared_prefs(vk::COPIES), orig_saved).unwrap();
    fs::write(orig.shared_prefs("like_owners"), orig_owners).unwrap();
    fs::write(orig.shared_prefs(vk::FILE), orig_excl).unwrap();
    fs::write(orig.shared_prefs(keys::sp::FRIENDS), orig_friends).unwrap();
    fs::write(orig.covers_dir().join("pl1.jpg"), b"orig-cover").unwrap();
    let orig_zip = archive(&orig, "original.zip");

    let live = Profile::at(root.join("live"));
    let mut pv_orig = preview(&orig_zip, root).unwrap();
    assert_eq!((pv_orig.saved_vk, pv_orig.excluded_vk), (1, 1));
    pv_orig.choices.main = Some("VK".into());
    pv_orig.choices.saved_vk_only = false;
    pv_orig.choices.show_removed_vk = true;
    restore(&orig_zip, &live, &pv_orig.choices);

    let inter = source(&root.join("intermediate"), false);
    {
        let (conn, _) = db::open(&inter.song_db()).unwrap();
        conn.execute("DELETE FROM song", []).unwrap();
        conn.execute(
            "INSERT INTO song(id,title,duration,liked,likedDate,totalPlayTime,playbackPosition) VALUES ('inter_song01','Inter',90,1,9,8,7)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO playlist (id, name, createdAt, lastUpdateTime, isEditable, bookmarkedAt, isLocal, isAutoSync, browseId) VALUES ('p_inter','Intermediate',0,0,1,NULL,1,0,NULL)",
            [],
        )
        .unwrap();
    }
    let mut inter_prefs = Prefs::default();
    inter_prefs.set("interSetting", PrefValue::Bool(true));
    inter_prefs.set(
        keys::yandex::ACCESS_TOKEN,
        PrefValue::String("tok-inter".into()),
    );
    inter_prefs.set(
        keys::yandex::USERNAME,
        PrefValue::String("inter_listener".into()),
    );
    inter_prefs.set(vk::PRIMARY, PrefValue::String("YANDEX".into()));
    fs::write(inter.prefs_pb(), inter_prefs.encode()).unwrap();
    fs::write(
        inter.shared_prefs("intermediate"),
        r#"<map><string name="note">inter</string></map>"#,
    )
    .unwrap();
    fs::write(inter.covers_dir().join("inter.jpg"), b"inter-cover").unwrap();
    let inter_zip = archive(&inter, "intermediate.zip");

    let pv_inter = preview(&inter_zip, root).unwrap();
    let report1 = import_selected(
        &inter_zip,
        &live,
        &Default::default(),
        Some(&pv_inter.choices),
    )
    .unwrap();
    assert_eq!(report1.covers, 1);
    let snap1 = report1
        .snapshot
        .expect("expected snapshot before overwrite");
    assert!(snap1.exists());
    fs::write(live.root().join("home_feed.json"), b"{}").unwrap();
    fs::write(live.root().join("pc_queue.json"), b"[]").unwrap();

    // Sanity check intermediate state before rollback.
    let inter_vault = Vault::load(&live).unwrap();
    assert_eq!(
        inter_vault.pref(keys::yandex::ACCESS_TOKEN),
        Some("tok-inter")
    );
    assert_eq!(inter_vault.pref(keys::vk::ACCESS_TOKEN), None);
    assert!(live.shared_prefs("intermediate").exists());
    assert!(live.covers_dir().join("inter.jpg").exists());

    let pv_snap1 = preview(&snap1, root).unwrap();
    assert_eq!(pv_snap1.songs, 6);
    assert_eq!(pv_snap1.playlists, 1);
    assert_eq!(pv_snap1.accounts.spotify.as_deref(), Some("listener"));
    assert_eq!(pv_snap1.accounts.yandex.as_deref(), Some("listener2"));
    assert_eq!(pv_snap1.accounts.vk.as_deref(), Some("27"));
    assert!(pv_snap1.accounts.friends_key);
    assert_eq!((pv_snap1.saved_vk, pv_snap1.excluded_vk), (1, 1));
    assert!(pv_snap1.has_exclusion_list);
    assert_eq!(pv_snap1.choices.main.as_deref(), Some("VK"));
    assert!(!pv_snap1.choices.saved_vk_only);
    assert!(pv_snap1.choices.show_removed_vk);

    // Roll snap1 back into the live profile itself.
    let report2 =
        import_selected(&snap1, &live, &Default::default(), Some(&pv_snap1.choices)).unwrap();
    assert_eq!(report2.covers, 1);
    let snap2 = report2
        .snapshot
        .expect("expected reverse snapshot of intermediate profile");
    assert_ne!(snap2, snap1);
    assert!(snap1.exists() && snap2.exists());
    assert!(
        snap2
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix("before-import-"))
            .and_then(|n| n.strip_suffix(".backup.dpapi"))
            .and_then(|n| n.parse::<u128>().ok())
            .is_some()
    );

    let (conn, _) = db::open_read_only(&live.song_db()).unwrap();
    let songs: i64 = conn
        .query_row("SELECT count(*) FROM song", [], |r| r.get(0))
        .unwrap();
    let ordinary: i64 = conn
        .query_row(
            "SELECT count(*) FROM song WHERE id='ordinary001' AND liked=1 AND likedDate=123 AND totalPlayTime=456 AND playbackPosition=78",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let inter_song: i64 = conn
        .query_row(
            "SELECT count(*) FROM song WHERE id='inter_song01'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let orig_pl: i64 = conn
        .query_row(
            "SELECT count(*) FROM playlist WHERE id='p_orig' AND name='Original'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let inter_pl: i64 = conn
        .query_row(
            "SELECT count(*) FROM playlist WHERE id='p_inter'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        (songs, ordinary, inter_song, orig_pl, inter_pl),
        (6, 1, 0, 1, 0)
    );

    let prefs = settings(&live);
    assert_eq!(prefs.get_str(vk::PRIMARY), Some("VK"));
    assert_eq!(prefs.get_bool(vk::ONLY_SAVED), Some(false));
    assert_eq!(prefs.get_bool(vk::SHOW_REMOVED), Some(true));
    assert_eq!(prefs.get_bool("fixtureSetting"), Some(true));
    assert_eq!(prefs.get_bool("interSetting"), None);
    assert_eq!(prefs.get_str(keys::spotify::SP_DC), None);
    assert_eq!(prefs.get_str(keys::yandex::ACCESS_TOKEN), None);
    assert_eq!(prefs.get_str(keys::vk::ACCESS_TOKEN), None);

    let vault = Vault::load(&live).unwrap();
    assert_eq!(vault.pref(keys::spotify::SP_DC), Some("fixture"));
    assert_eq!(vault.pref(keys::yandex::ACCESS_TOKEN), Some("fixture"));
    assert_eq!(vault.pref(keys::vk::ACCESS_TOKEN), Some("fixture"));
    assert_eq!(
        vault.shared(keys::sp::FRIENDS, keys::sp::FRIENDS_SECRET_KEY),
        Some("1122")
    );

    let live_excl =
        SharedPrefs::parse(&fs::read_to_string(live.shared_prefs(vk::FILE)).unwrap()).unwrap();
    let live_saved =
        SharedPrefs::parse(&fs::read_to_string(live.shared_prefs(vk::COPIES)).unwrap()).unwrap();
    let live_owners =
        SharedPrefs::parse(&fs::read_to_string(live.shared_prefs("like_owners")).unwrap()).unwrap();
    let live_friends =
        SharedPrefs::parse(&fs::read_to_string(live.shared_prefs(keys::sp::FRIENDS)).unwrap())
            .unwrap();
    assert_eq!(live_excl, SharedPrefs::parse(orig_excl).unwrap());
    assert_eq!(live_saved, SharedPrefs::parse(orig_saved).unwrap());
    assert_eq!(live_owners, SharedPrefs::parse(orig_owners).unwrap());
    assert_eq!(
        live_friends,
        SharedPrefs::parse(r#"<map><string name="name">me</string></map>"#).unwrap()
    );
    assert!(!live.shared_prefs("intermediate").exists());
    assert_eq!(
        fs::read(live.covers_dir().join("pl1.jpg")).unwrap(),
        b"orig-cover"
    );
    assert!(!live.covers_dir().join("inter.jpg").exists());
    assert!(!live.root().join("home_feed.json").exists());
    assert!(!live.root().join("pc_queue.json").exists());

    // The reverse snapshot preserves the intermediate profile that was overwritten.
    let pv_snap2 = preview(&snap2, root).unwrap();
    assert_eq!(pv_snap2.songs, 1);
    assert_eq!(pv_snap2.playlists, 1);
    assert_eq!(pv_snap2.accounts.yandex.as_deref(), Some("inter_listener"));
    assert_eq!(pv_snap2.accounts.spotify, None);
    assert_eq!(pv_snap2.accounts.vk, None);
    assert!(!pv_snap2.accounts.friends_key);
    assert_eq!(pv_snap2.choices.main.as_deref(), Some("YANDEX"));
    assert!(!pv_snap2.choices.saved_vk_only);
    assert!(!pv_snap2.choices.show_removed_vk);
}
