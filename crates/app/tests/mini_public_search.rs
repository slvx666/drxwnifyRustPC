//! Opt in with cargo test --test mini_public_search -- --ignored --test-threads=1
//! Public searches use a fresh, empty profile. Playback checks require an audio device
//! and set the application's own gain to zero before starting a single public track.

use std::time::Duration;

use drx_app::{App, EditionProfile, SearchSource};
use drx_core::paths::Profile;

fn check(source: SearchSource, query: &str) {
    let dir = tempfile::tempdir().unwrap();
    let profile = Profile::at(dir.path());
    // On an empty library a single public catalog may legitimately deliver
    // just the final reply. A matching local row must arrive while it loads.
    if source == SearchSource::All {
        let (db, _) = drx_core::db::open(&profile.song_db()).unwrap();
        db.execute(
            "INSERT INTO song(id,title,duration,liked,likedDate,totalPlayTime,playbackPosition)
            VALUES('localtest01','Daft Punk fixture',180,1,1,0,0)",
            [],
        )
        .unwrap();
    }
    let app = App::start(profile, EditionProfile::mini()).unwrap();
    let mut saw_partial = false;
    let page = app.runtime().block_on(async {
        tokio::time::timeout(Duration::from_secs(45), async {
            if source == SearchSource::All {
                app.search_progressive(query, source, |page| {
                    saw_partial |= page.partial && !page.results.tracks.is_empty();
                })
                .await
            } else {
                app.search_page(query, source).await
            }
        })
        .await
        .expect("public search timed out")
        .expect("public search failed")
    });

    assert!(
        !page.results.tracks.is_empty(),
        "{source:?} returned no tracks"
    );
    if source == SearchSource::All {
        assert!(saw_partial, "no intermediate snapshot with tracks");
        assert!(page.results.tracks.iter().any(|t| t.id == "localtest01"));
        assert!(
            page.results.tracks.iter().any(|t| t.id != "localtest01"),
            "no remote matches"
        );
        return;
    }
    for track in &page.results.tracks {
        let id = track.id.as_str();
        let prefixed = |prefix| id.strip_prefix(prefix).is_some_and(|s| !s.is_empty());
        let valid = match source {
            SearchSource::Main => id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric()),
            SearchSource::YouTubeMusic => {
                id.len() == 11
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            }
            SearchSource::SoundCloud => prefixed("src:SOUNDCLOUD:"),
            SearchSource::Bandcamp => prefixed("src:BANDCAMP:"),
            SearchSource::Audius => prefixed("src:AUDIUS:"),
            _ => unreachable!(),
        };
        assert!(valid, "unexpected {source:?} track ID {id:?}");
    }
}

#[test]
#[ignore = "uses public network"]
fn spotify_without_login() {
    check(SearchSource::Main, "Daft Punk");
}

#[test]
#[ignore = "uses public network"]
fn soundcloud() {
    check(SearchSource::SoundCloud, "Skrillex");
}

#[test]
#[ignore = "uses public network"]
fn youtube_music() {
    check(SearchSource::YouTubeMusic, "The Weeknd");
}

#[test]
#[ignore = "uses public network"]
fn bandcamp() {
    check(SearchSource::Bandcamp, "Tycho Awake");
}

#[test]
#[ignore = "uses public network"]
fn audius() {
    check(SearchSource::Audius, "RAC");
}

#[test]
#[ignore = "uses public network"]
fn all_progressive() {
    check(SearchSource::All, "Daft Punk");
}

fn play_direct(source: SearchSource, provider: &str, query: &str) {
    let dir = tempfile::tempdir().unwrap();
    let app = App::start(Profile::at(dir.path()), EditionProfile::mini()).unwrap();
    app.set_volume(0.0);
    for (id, _, _) in app.source_order() {
        if provider != "AUTO" && id != provider {
            app.set_source_on(id, false);
        }
    }
    let page = app
        .runtime()
        .block_on(app.search_page(query, source))
        .expect("search failed");
    let track = page.playable.into_iter().next().expect("no playable match");
    let id = track.track.id.clone();
    app.play_found(vec![track], 0);
    let status = app.now_playing();
    let started = std::time::Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(100));
        let current = status.borrow().clone();
        assert!(current.error.is_none(), "{provider} stream failed to open");
        if app.clock().position_s > 0.6 {
            assert_eq!(current.track.as_ref().map(|t| &t.id), Some(&id));
            app.toggle_play();
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(22),
            "{provider} playback did not advance"
        );
    }
}

#[test]
#[ignore = "uses public network and muted audio output"]
fn play_bandcamp() {
    play_direct(
        SearchSource::Bandcamp,
        "BANDCAMP",
        "Monkeys Spinning Monkeys 2026 LOST LANDS DUBSTEP REMIX",
    );
}

#[test]
#[ignore = "uses public network and muted audio output"]
fn play_bandcamp_with_other_sources() {
    play_direct(SearchSource::Bandcamp, "AUTO", "Tycho Awake");
}

#[test]
#[ignore = "uses public network and muted audio output"]
fn play_audius() {
    play_direct(SearchSource::Audius, "AUDIUS", "RAC");
}

#[test]
#[ignore = "uses public network and muted audio output"]
fn play_soundcloud() {
    play_direct(SearchSource::SoundCloud, "SOUNDCLOUD", "Skrillex");
}

#[test]
#[ignore = "uses public network and muted audio output"]
fn play_youtube_music() {
    play_direct(SearchSource::YouTubeMusic, "YOUTUBE", "The Weeknd");
}
