//! Backups in the Android format (`spec/CRITICAL.md` 4.1, `android/.../viewmodels/BackupRestoreViewModel.kt`).
//!
//! A backup is a ZIP with `settings.preferences_pb`, `song.db` (Room v40, WAL merged), `shared_prefs/<name>.xml`
//! and `covers/<file>`. The PC profile has the same layout ([`drx_core::paths::Profile`]), so:
//! - importing = check the database version, take a snapshot of the current profile, copy the files in;
//! - creating = checkpoint the database and zip the files. The phone can restore it.
//!
//! What import changes on purpose:
//! - YouTube session keys are dropped (decision D-012), the user signs in to YouTube on the PC again;
//! - chat cursors (`chat.xml`, `cursor_*`) are removed so chat history is fetched again from the relays
//!   (`chat.db` is not in backups; decision D-011).
//!
//! Callers must close the profile's database before importing.

use drx_core::db::{self, SchemaState};
use drx_core::keys;
use drx_core::paths::{Profile, write_atomic};
use drx_core::prefs::{PrefValue, Prefs};
use drx_core::secrets::{self, Vault};
use drx_core::shared_prefs::SharedPrefs;
use drx_core::vk_exclusions::{self as vk, Exclusions};
use std::fs::File;
use std::io::{Cursor, Read, Seek, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum BackupError {
    #[error("not a Drxwnify backup: {0}")]
    NotABackup(String),
    #[error(
        "the backup is from an older app version (database {0}); importing old backups is not supported yet"
    )]
    TooOld(i64),
    #[error("the backup is from a newer app version (database {0}); update Drxwnify for PC")]
    TooNew(i64),
    #[error("zip: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Core(#[from] drx_core::CoreError),
    #[error("database: {0}")]
    Db(#[from] rusqlite::Error),
}

pub type Result<T> = std::result::Result<T, BackupError>;

/// Which accounts a backup (or profile) holds. Names only, never secrets.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Accounts {
    pub spotify: Option<String>,
    pub yandex: Option<String>,
    pub vk: Option<String>,
    pub youtube: Option<String>,
    pub friends_key: bool,
}

#[derive(Debug, Clone)]
pub struct BackupPreview {
    pub songs: i64,
    pub playlists: i64,
    pub history_events: i64,
    pub has_settings: bool,
    pub accounts: Accounts,
    pub saved_vk: usize,
    pub excluded_vk: usize,
    pub has_exclusion_list: bool,
    pub choices: RestoreChoices,
}

#[derive(Debug, Clone, Default)]
pub struct ImportReport {
    pub snapshot: Option<PathBuf>,
    pub shared_prefs_files: usize,
    pub covers: usize,
    pub youtube_session_dropped: bool,
    pub chat_cursors_reset: usize,
    pub accounts: Accounts,
}

/// SharedPreferences files Android never puts in a backup, and WebView files that mean nothing on the PC.
fn skip_shared_prefs(name: &str) -> bool {
    name.starts_with("WebView")
        || name.starts_with("com.google")
        || name.starts_with("AwOriginVisitLogger")
}

/// A safe relative path inside the archive, or None for anything with `..`, roots or drive letters.
fn safe_entry(name: &str) -> Option<&str> {
    let ok = !name.is_empty()
        && !name.starts_with('/')
        && !name.contains('\\')
        && !name.contains(':')
        && !name.split(['/', '\\']).any(|p| p == ".." || p == ".");
    ok.then_some(name)
}

fn non_empty(p: &Prefs, key: &str) -> bool {
    p.get_str(key).is_some_and(|s| !s.trim().is_empty())
}

fn accounts_from(prefs: &Prefs, friends: Option<&SharedPrefs>) -> Accounts {
    let name = |present: bool, name_key: &str, fallback: &str| -> Option<String> {
        present.then(|| {
            prefs
                .get_str(name_key)
                .filter(|s| !s.is_empty())
                .unwrap_or(fallback)
                .to_string()
        })
    };
    Accounts {
        spotify: name(
            non_empty(prefs, keys::spotify::SP_DC),
            keys::spotify::USERNAME,
            "Spotify",
        ),
        yandex: name(
            non_empty(prefs, keys::yandex::ACCESS_TOKEN),
            keys::yandex::USERNAME,
            "Yandex",
        ),
        vk: non_empty(prefs, keys::vk::ACCESS_TOKEN).then(|| {
            prefs
                .get_str(keys::vk::USER_ID)
                .and_then(|s| s.trim().parse::<i64>().ok())
                .filter(|&id| id > 0)
                .map(|id| id.to_string())
                .unwrap_or_else(|| "VK".to_owned())
        }),
        youtube: name(
            non_empty(prefs, keys::youtube::COOKIE),
            keys::youtube::ACCOUNT_NAME,
            "YouTube",
        ),
        friends_key: friends
            .and_then(|f| f.get_str(keys::sp::FRIENDS_SECRET_KEY))
            .is_some_and(|k| !k.is_empty()),
    }
}

trait ArchiveReader: Read + Seek {}
impl<T: Read + Seek> ArchiveReader for T {}

fn is_snapshot(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("dpapi"))
}

struct Archive {
    zip: zip::ZipArchive<Box<dyn ArchiveReader>>,
}

impl Archive {
    fn open(path: &Path) -> Result<Self> {
        let input: Box<dyn ArchiveReader> = if is_snapshot(path) {
            // Keep the decrypted copy in memory, never next to the snapshot.
            Box::new(Cursor::new(secrets::unprotect_bytes(&std::fs::read(
                path,
            )?)?))
        } else {
            Box::new(File::open(path)?)
        };
        let zip =
            zip::ZipArchive::new(input).map_err(|e| BackupError::NotABackup(e.to_string()))?;
        Ok(Self { zip })
    }
    fn names(&self) -> Vec<String> {
        self.zip
            .file_names()
            .filter_map(|n| n.ok().map(|n| n.into_owned()))
            .collect()
    }
    fn read(&mut self, name: &str) -> Result<Option<Vec<u8>>> {
        let mut f = match self.zip.by_name(name) {
            Ok(f) => f,
            Err(zip::result::ZipError::FileNotFound) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        // Only settings/XML are read into memory. Databases and covers are streamed.
        const LIMIT: u64 = 64 * 1024 * 1024;
        if f.size() > LIMIT {
            return Err(BackupError::NotABackup(
                "слишком большой файл настроек".into(),
            ));
        }
        let mut buf = Vec::with_capacity(f.size().min(128 * 1024) as usize);
        (&mut f).take(LIMIT + 1).read_to_end(&mut buf)?;
        if buf.len() as u64 > LIMIT {
            return Err(BackupError::NotABackup(
                "слишком большой файл настроек".into(),
            ));
        }
        Ok(Some(buf))
    }
    fn extract_to(&mut self, name: &str, dest: &Path) -> Result<bool> {
        let mut f = match self.zip.by_name(name) {
            Ok(f) => f,
            Err(zip::result::ZipError::FileNotFound) => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut out = File::create(dest)?;
        std::io::copy(&mut f, &mut out)?;
        Ok(true)
    }
}

fn check_db(path: &Path) -> Result<(i64, i64, i64)> {
    let (conn, state) = db::open_read_only(path)?;
    match state {
        SchemaState::Current => {}
        SchemaState::Older(v) => return Err(BackupError::TooOld(v)),
        SchemaState::Newer(v) => return Err(BackupError::TooNew(v)),
        SchemaState::Created | SchemaState::Foreign => {
            return Err(BackupError::NotABackup(
                "song.db is not a Drxwnify database".into(),
            ));
        }
    }
    let integrity: String = conn.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
    if integrity != "ok" {
        return Err(BackupError::NotABackup("повреждена база библиотеки".into()));
    }
    let count = |t: &str| {
        conn.query_row(&format!("SELECT count(*) FROM {t}"), [], |r| {
            r.get::<_, i64>(0)
        })
    };
    Ok((count("song")?, count("playlist")?, count("event")?))
}

struct Scratch(PathBuf);
impl Scratch {
    fn new(root: &Path) -> Result<Self> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        std::fs::create_dir_all(root)?;
        let name = format!(
            ".restore-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let path = root.join(name);
        std::fs::create_dir(&path)?;
        Ok(Self(path))
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Validate exactly the preference files we will install. Preview can discard
/// unrelated XML immediately, even for an archive with a large chat cache.
fn visit_shared(a: &mut Archive, mut visit: impl FnMut(&str, SharedPrefs)) -> Result<()> {
    for entry in a.names() {
        let Some(file) = safe_entry(&entry).and_then(|s| s.strip_prefix("shared_prefs/")) else {
            continue;
        };
        let Some(name) = file.strip_suffix(".xml") else {
            continue;
        };
        if name.is_empty() || name.contains('/') || skip_shared_prefs(name) {
            continue;
        }
        let data = a
            .read(&entry)?
            .ok_or_else(|| BackupError::NotABackup("файл настроек недоступен".into()))?;
        let text = std::str::from_utf8(&data)
            .map_err(|_| BackupError::NotABackup("повреждена кодировка настроек".into()))?;
        visit(name, SharedPrefs::parse(text)?);
    }
    Ok(())
}

/// Reads a backup without changing the active database. Preview sidecars stay in a unique scratch folder.
pub fn preview(backup: &Path, scratch: &Path) -> Result<BackupPreview> {
    let mut a = Archive::open(backup)?;
    let dir = Scratch::new(scratch)?;
    let db_path = dir.0.join("song.db");
    if !a.extract_to("song.db", &db_path)? {
        return Err(BackupError::NotABackup("нет song.db".into()));
    }
    let (songs, playlists, history_events) = check_db(&db_path)?;
    let raw = a.read("settings.preferences_pb")?;
    let has_settings = raw.is_some();
    let prefs = raw
        .as_deref()
        .map(Prefs::decode)
        .transpose()?
        .unwrap_or_default();
    let (mut friends, mut sp, mut owners, mut saved) = (
        None,
        SharedPrefs::default(),
        SharedPrefs::default(),
        SharedPrefs::default(),
    );
    visit_shared(&mut a, |name, p| match name {
        keys::sp::FRIENDS => friends = Some(p),
        vk::FILE => sp = p,
        "like_owners" => owners = p,
        vk::COPIES => saved = p,
        _ => {}
    })?;
    let accounts = accounts_from(&prefs, friends.as_ref());
    let groups = vk::copy_groups(&saved, &prefs);
    let exclusions = Exclusions::read(&sp, &prefs).with_groups(&groups);
    let has_exclusion_list = accounts.vk.is_some()
        && (sp.get_i64("version").is_some_and(|v| v >= 1) || exclusions.count() > 0);
    let main = accounts
        .choices()
        .find(|(k, _)| Some(*k) == prefs.get_str(vk::PRIMARY))
        .or_else(|| accounts.choices().next())
        .map(|(k, _)| k.to_string());
    let saved_vk = if accounts.vk.is_some() {
        let (c, _) = db::open_read_only(&db_path)?;
        let owner = vk::owner_tag(&prefs);
        let mut st = c.prepare(&format!(
            "SELECT vk_id,song_id FROM ({}) WHERE vk_id IS NOT NULL",
            vk::SAVED_VK
        ))?;
        let mut keys = std::collections::HashSet::new();
        for row in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (id, song) = row?;
            if !vk::belongs_to(&owners, &song, &owner) {
                continue;
            }
            if !exclusions.contains(&id)
                && let Some(base) = vk::group_key(&id, &groups)
            {
                keys.insert(base);
            }
        }
        keys.len()
    } else {
        0
    };
    // An older phone has no deletion log. Present the actual saved rows instead of guessing
    // which of the other tracks the owner deleted. The user can opt in to a fresh VK read.
    let saved_vk_only = accounts.vk.is_some() && prefs.get_bool(vk::ONLY_SAVED).unwrap_or(true);
    let excluded_vk = if accounts.vk.is_some() {
        exclusions.count()
    } else {
        0
    };
    // An explicit rollback of the internal Windows snapshot restores its view.
    // External imports always offer to skip previously removed songs by default.
    let show_removed_vk = accounts.vk.is_some()
        && is_snapshot(backup)
        && prefs.get_bool(vk::SHOW_REMOVED).unwrap_or(false);
    Ok(BackupPreview {
        songs,
        playlists,
        history_events,
        has_settings,
        accounts,
        saved_vk,
        excluded_vk,
        has_exclusion_list,
        choices: RestoreChoices {
            main,
            saved_vk_only,
            show_removed_vk,
        },
    })
}

/// These options affect the view of VK My Music, never other playlists or remote accounts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RestoreChoices {
    pub main: Option<String>,
    pub saved_vk_only: bool,
    pub show_removed_vk: bool,
}

impl Accounts {
    pub fn choices(&self) -> impl Iterator<Item = (&'static str, &'static str)> + '_ {
        [
            ("SPOTIFY", "Spotify", self.spotify.is_some()),
            ("YANDEX", "Яндекс Музыка", self.yandex.is_some()),
            ("VK", "ВКонтакте", self.vk.is_some()),
        ]
        .into_iter()
        .filter(|x| x.2)
        .map(|(key, label, _)| (key, label))
    }
}

/// Options for [`import_android_backup`].
#[derive(Debug, Clone, Default)]
pub struct ImportOptions {
    /// Keep the YouTube session from the backup. Off by default (D-012).
    pub keep_youtube_session: bool,
}

/// Replaces the profile with the backup's contents. Takes a snapshot of the current profile first.
pub fn import_android_backup(
    backup: &Path,
    profile: &Profile,
    opts: &ImportOptions,
) -> Result<ImportReport> {
    import_selected(backup, profile, opts, None)
}

pub fn import_selected(
    backup: &Path,
    profile: &Profile,
    opts: &ImportOptions,
    choices: Option<&RestoreChoices>,
) -> Result<ImportReport> {
    let mut a = Archive::open(backup)?;
    let names = a.names();
    if !names.iter().any(|n| n == "song.db") {
        return Err(BackupError::NotABackup("no song.db inside".into()));
    }

    // 1. Database: extract next to the profile and check it before touching anything.
    let staging = Scratch::new(profile.root())?;
    let staged = Profile::at(staging.0.join("new"));
    staged.ensure_dirs()?;
    let staged_db = staged.song_db();
    a.extract_to("song.db", &staged_db)?;
    check_db(&staged_db)?;

    let mut report = ImportReport::default();
    // 2. Settings.
    let mut prefs = match a.read("settings.preferences_pb")? {
        Some(b) => Prefs::decode(&b)?,
        None => Prefs::default(),
    };
    if !opts.keep_youtube_session {
        for k in keys::youtube::SESSION_KEYS {
            report.youtube_session_dropped |= prefs.remove(k).is_some();
        }
    }

    // 3. SharedPreferences: parse all first, so a broken file aborts before anything is replaced.
    let mut sp_files: Vec<(String, SharedPrefs)> = Vec::new();
    visit_shared(&mut a, |name, mut sp| {
        if name == keys::sp::CHAT {
            let before = sp.values.len();
            sp.values
                .retain(|k, _| !k.starts_with(keys::sp::CHAT_CURSOR_PREFIX));
            report.chat_cursors_reset = before - sp.values.len();
        }
        sp_files.push((name.to_string(), sp));
    })?;
    let friends = sp_files
        .iter()
        .find(|(n, _)| n == keys::sp::FRIENDS)
        .map(|(_, s)| s);
    report.accounts = accounts_from(&prefs, friends);
    if let Some(choices) = choices {
        if let Some(main) = &choices.main {
            if !report.accounts.choices().any(|(key, _)| key == main) {
                return Err(BackupError::NotABackup(
                    "выбранного аккаунта нет в копии".into(),
                ));
            }
            prefs.set(vk::PRIMARY, PrefValue::String(main.clone()));
        }
        if report.accounts.vk.is_some() {
            prefs.set(vk::ONLY_SAVED, PrefValue::Bool(choices.saved_vk_only));
            prefs.set(vk::SHOW_REMOVED, PrefValue::Bool(choices.show_removed_vk));
        }
    }

    // Secrets leave the plain files and go to the encrypted vault (the import replaces the old vault too).
    let mut vault = Vault::default();
    vault.take_from_prefs(&mut prefs);
    for (name, sp) in &mut sp_files {
        vault.take_from_shared(name, sp);
    }

    // Finish the entire replacement, including the vault and covers, away from the live profile.
    vault.save(&staged)?;
    write_atomic(&staged.prefs_pb(), &prefs.encode())?;
    for (name, sp) in &sp_files {
        write_atomic(&staged.shared_prefs(name), sp.to_xml().as_bytes())?;
    }
    report.shared_prefs_files = sp_files.len();
    for n in &names {
        let Some(rel) = safe_entry(n) else { continue };
        let Some(file) = rel.strip_prefix("covers/") else {
            continue;
        };
        if file.is_empty() || file.contains('/') {
            continue;
        }
        if a.extract_to(n, &staged.covers_dir().join(file))? {
            report.covers += 1;
        }
    }
    profile.ensure_dirs()?;
    // 5. Snapshot of the current profile, if there is one.
    if profile.song_db().try_exists()? {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        // The snapshot holds secrets, so it is stored encrypted for the current user.
        let plain = write_archive(profile, Cursor::new(Vec::new()))?.into_inner();
        let snap = profile
            .snapshots_dir()
            .join(format!("before-import-{stamp}.backup.dpapi"));
        write_atomic(&snap, &secrets::protect_bytes(&plain)?)?;
        report.snapshot = Some(snap);
    }

    // Same-volume renames. Keep the previous files until every move succeeded.
    let previous = staging.0.join("previous");
    std::fs::create_dir(&previous)?;
    let mut saved = Vec::new();
    let mut installed = Vec::new();
    let swapped = (|| -> std::io::Result<()> {
        for name in [
            "song.db-wal",
            "song.db-shm",
            "song.db",
            "settings.preferences_pb",
            "secrets.dat",
            "shared_prefs",
            "covers",
            "home_feed.json",
            "pc_queue.json",
        ] {
            let path = profile.root().join(name);
            if path.try_exists()? {
                std::fs::rename(&path, previous.join(name))?;
                saved.push(name);
            }
            let new = staged.root().join(name);
            if new.try_exists()? {
                std::fs::rename(new, &path)?;
                installed.push(name);
            }
        }
        Ok(())
    })();
    if let Err(e) = swapped {
        let mut incomplete = false;
        for name in installed.into_iter().rev() {
            incomplete |=
                std::fs::rename(profile.root().join(name), staged.root().join(name)).is_err();
        }
        for name in saved.into_iter().rev() {
            incomplete |= std::fs::rename(previous.join(name), profile.root().join(name)).is_err();
        }
        if incomplete {
            // Never remove files we could not return. The encrypted snapshot is also retained.
            std::mem::forget(staging);
            return Err(BackupError::Io(std::io::Error::other(format!(
                "{e}. Копия профиля: {}",
                previous.display()
            ))));
        }
        if let Some(snapshot) = report.snapshot {
            let _ = std::fs::remove_file(snapshot);
        }
        return Err(e.into());
    }
    tracing::info!(
        shared_prefs = report.shared_prefs_files,
        covers = report.covers,
        cursors_reset = report.chat_cursors_reset,
        "backup imported"
    );
    Ok(report)
}

/// Writes the profile as an Android-compatible backup (SYS-200). The phone can restore it.
pub fn create_backup(profile: &Profile, out: &Path) -> Result<()> {
    let dir = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stage = Scratch::new(dir)?;
    let tmp = stage.0.join("export.partial");
    write_archive(profile, File::create(&tmp)?)?.sync_all()?;
    std::fs::rename(tmp, out)?;
    Ok(())
}

fn write_archive<W: Write + Seek>(profile: &Profile, writer: W) -> Result<W> {
    // SQLite's online backup includes committed WAL pages even while a reader
    // is open. Compress the stable copy instead of the changing live file.
    let work = Scratch::new(profile.root())?;
    let copy = work.0.join("song.db");
    {
        let src = rusqlite::Connection::open_with_flags(
            profile.song_db(),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        src.backup(rusqlite::MAIN_DB, &copy, rusqlite::backup::NO_PROGRESS)?;
    }
    check_db(&copy)?;
    let vault = Vault::load(profile)?;
    let mut zw = zip::ZipWriter::new(writer);
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    // Settings and SharedPreferences get their secrets back, so the phone restores sessions and the friends key.
    let mut prefs = match std::fs::read(profile.prefs_pb()) {
        Ok(b) => Prefs::decode(&b)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Prefs::default(),
        Err(e) => return Err(e.into()),
    };
    vault.restore_into_prefs(&mut prefs);
    zw.start_file("settings.preferences_pb", opts)?;
    zw.write_all(&prefs.encode())?;
    add_file(&mut zw, opts, "song.db", &copy)?;
    for dir in ["shared_prefs", "covers"] {
        let d = profile.root().join(dir);
        if !d.is_dir() {
            continue;
        }
        let mut files: Vec<_> = std::fs::read_dir(&d)?
            .map(|e| e.map(|e| e.path()))
            .collect::<std::io::Result<_>>()?;
        files.sort();
        for p in files {
            if let Some(n) = p.file_name().and_then(|n| n.to_str()) {
                if n.starts_with('.') {
                    continue;
                }
                if dir == "shared_prefs" {
                    let Some(name) = n.strip_suffix(".xml") else {
                        continue;
                    };
                    if skip_shared_prefs(name) {
                        continue;
                    }
                    let mut sp = SharedPrefs::parse(&std::fs::read_to_string(&p)?)?;
                    vault.restore_into_shared(name, &mut sp);
                    zw.start_file(format!("{dir}/{n}"), opts)?;
                    zw.write_all(sp.to_xml().as_bytes())?;
                    continue;
                }
                add_file(&mut zw, opts, &format!("{dir}/{n}"), &p)?;
            }
        }
    }
    Ok(zw.finish()?)
}

fn add_file<W: Write + Seek>(
    zw: &mut zip::ZipWriter<W>,
    opts: zip::write::SimpleFileOptions,
    name: &str,
    path: &Path,
) -> Result<()> {
    if path.is_file() {
        zw.start_file(name, opts)?;
        let mut f = File::open(path)?;
        std::io::copy(&mut f, zw)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unsafe_paths() {
        assert!(safe_entry("../x").is_none());
        assert!(safe_entry("shared_prefs/../../x.xml").is_none());
        assert!(safe_entry("/etc/x").is_none());
        assert!(safe_entry("C:/x").is_none());
        assert_eq!(
            safe_entry("shared_prefs/chat.xml"),
            Some("shared_prefs/chat.xml")
        );
    }

    fn make_profile(dir: &Path) -> Profile {
        let p = Profile::at(dir);
        p.ensure_dirs().unwrap();
        let (conn, _) = db::open(&p.song_db()).unwrap();
        conn.execute("INSERT INTO playlist (id, name, createdAt, lastUpdateTime, isEditable, bookmarkedAt, isLocal, isAutoSync, browseId) VALUES ('p1','Test',0,0,1,NULL,1,0,NULL)", []).ok();
        drop(conn);
        let mut prefs = Prefs::default();
        prefs.set(
            keys::spotify::SP_DC,
            drx_core::prefs::PrefValue::String("secret".into()),
        );
        prefs.set(
            keys::spotify::USERNAME,
            drx_core::prefs::PrefValue::String("me".into()),
        );
        prefs.set(
            keys::youtube::COOKIE,
            drx_core::prefs::PrefValue::String("yt".into()),
        );
        write_atomic(&p.prefs_pb(), &prefs.encode()).unwrap();
        let chat = "<map>\n<long name=\"cursor_abc\" value=\"5\" />\n<string name=\"other\">x</string>\n</map>";
        write_atomic(&p.shared_prefs("chat"), chat.as_bytes()).unwrap();
        write_atomic(
            &p.shared_prefs("friends"),
            b"<map><string name=\"sk\">00</string></map>",
        )
        .unwrap();
        p
    }

    #[test]
    fn backup_roundtrip_drops_youtube_and_cursors() {
        let src = tempfile::tempdir().unwrap();
        let profile = make_profile(src.path());
        let file = src.path().join("out.backup");
        create_backup(&profile, &file).unwrap();

        let scratch = tempfile::tempdir().unwrap();
        let pv = preview(&file, scratch.path()).unwrap();
        assert_eq!(pv.accounts.spotify.as_deref(), Some("me"));
        assert!(pv.accounts.youtube.is_some());
        assert!(pv.accounts.friends_key);

        let dst = tempfile::tempdir().unwrap();
        let target = Profile::at(dst.path());
        let r = import_android_backup(&file, &target, &ImportOptions::default()).unwrap();
        assert!(r.youtube_session_dropped);
        assert_eq!(r.chat_cursors_reset, 1);
        assert_eq!(r.shared_prefs_files, 2);
        let prefs = Prefs::decode(&std::fs::read(target.prefs_pb()).unwrap()).unwrap();
        assert!(prefs.get_str(keys::youtube::COOKIE).is_none());
        // The session is in the vault, not in the plain settings file.
        assert!(prefs.get_str(keys::spotify::SP_DC).is_none());
        assert_eq!(
            Vault::load(&target).unwrap().pref(keys::spotify::SP_DC),
            Some("secret")
        );
        let friends = std::fs::read_to_string(target.shared_prefs("friends")).unwrap();
        assert!(!friends.contains("\"sk\""));
        // A backup made on the PC carries the secrets again, for the phone.
        let again = dst.path().join("again.backup");
        create_backup(&target, &again).unwrap();
        let pv2 = preview(&again, scratch.path()).unwrap();
        assert_eq!(pv2.accounts.spotify.as_deref(), Some("me"));
        assert!(pv2.accounts.friends_key);
        let chat =
            SharedPrefs::parse(&std::fs::read_to_string(target.shared_prefs("chat")).unwrap())
                .unwrap();
        assert!(chat.values.contains_key("other") && !chat.values.contains_key("cursor_abc"));

        // A second import keeps a snapshot of what was there.
        let r2 = import_android_backup(&file, &target, &ImportOptions::default()).unwrap();
        assert!(r2.snapshot.unwrap().exists());
    }

    /// Imports the real backup, when available. Set DRX_TEST_BACKUP. Not run in CI.
    #[test]
    fn real_backup_import() {
        let Ok(path) = std::env::var("DRX_TEST_BACKUP") else {
            return;
        };
        let dst = tempfile::tempdir().unwrap();
        let pv = preview(Path::new(&path), dst.path()).unwrap();
        assert!(pv.songs > 0);
        let target = Profile::at(dst.path().join("profile"));
        let r =
            import_android_backup(Path::new(&path), &target, &ImportOptions::default()).unwrap();
        assert!(r.shared_prefs_files > 10);
        let out = dst.path().join("again.backup");
        create_backup(&target, &out).unwrap();
        let pv2 = preview(&out, dst.path()).unwrap();
        assert_eq!(pv2.songs, pv.songs);
        assert_eq!(pv2.history_events, pv.history_events);
        eprintln!(
            "songs={} playlists={} events={} covers={} cursors_reset={} accounts: spotify={} yandex={} vk={} youtube_dropped={} friends_key={}",
            pv.songs,
            pv.playlists,
            pv.history_events,
            r.covers,
            r.chat_cursors_reset,
            r.accounts.spotify.is_some(),
            r.accounts.yandex.is_some(),
            r.accounts.vk.is_some(),
            r.youtube_session_dropped,
            r.accounts.friends_key
        );
    }
}
