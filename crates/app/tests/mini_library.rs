use drx_app::{App, EditionProfile, LibraryGroup, LibraryKind, RecentEntry, RecentKind};
use drx_catalog::model::Source;
use drx_core::{keys, paths::Profile, secrets::Vault};

#[test]
fn mini_only_shows_primary_likes_and_keeps_recent_ep() {
    let dir = tempfile::tempdir().unwrap();
    let profile = Profile::at(dir.path());
    let mut vault = Vault::default();
    vault.set_pref(keys::spotify::SP_DC, "fixture");
    vault.set_pref(keys::vk::ACCESS_TOKEN, "fixture");
    vault.save(&profile).unwrap();
    let app = App::start(profile, EditionProfile::mini()).unwrap();
    app.set_account_tab(Source::Spotify, true).unwrap();
    app.set_account_tab(Source::Vk, true).unwrap();
    app.record_recent(RecentEntry {
        id: "al:fixture".into(),
        title: "Test EP".into(),
        subtitle: "EP".into(),
        kind: RecentKind::Ep,
        remote: true,
        thumbnail: None,
        last_ms: 0,
    });
    app.runtime().block_on(async {
        for (source, id) in [
            (Source::Vk, "vk:liked"),
            (Source::Spotify, "sp:liked"),
            (Source::Vk, "vk:liked"),
        ] {
            app.set_main_account(source).unwrap();
            let rows = tokio::time::timeout(std::time::Duration::from_secs(3), async {
                loop {
                    let rows = app.library_entries().await.unwrap();
                    if rows.iter().any(|e| e.id == "al:fixture") {
                        break rows;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            assert!(!rows.iter().any(|e| e.kind == LibraryKind::Top));
            assert_eq!(
                rows.iter()
                    .filter(|e| e.group == LibraryGroup::Liked)
                    .map(|e| e.id.as_str())
                    .collect::<Vec<_>>(),
                [id]
            );
            assert_eq!(rows.iter().filter(|e| e.id == "al:fixture").count(), 1);
        }
    });
}
