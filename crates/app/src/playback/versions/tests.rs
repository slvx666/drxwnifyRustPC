use super::*;
use crate::playback::Playable;
use drx_resolver::provider::{AudioProvider, AudioStream, ProviderError};
use std::sync::{Arc, Mutex};

const VIDEO: &str = "Abc-123_xyz";
const CATALOG: &str = "0123456789ABCDEFGHIJKL";

fn track(id: &str) -> Track {
    Track {
        id: id.into(),
        title: "Song".into(),
        artists: vec![],
        album: None,
        duration_ms: 123000,
        isrc: None,
        explicit: false,
        plays: None,
    }
}

#[test]
fn direct_ids_preserve_provider_payloads() {
    for (provider, raw) in [
        (ProviderId::Soundcloud, "123456"),
        (ProviderId::Youtube, VIDEO),
        (ProviderId::Audius, "aB123"),
        (
            ProviderId::Bandcamp,
            "https://artist.bandcamp.com/track/song",
        ),
        (ProviderId::Vk, "-42_17_access_key"),
    ] {
        let id = format!("src:{}:{raw}", provider.name());
        for input in [id.clone(), format!("mfb:{id}")] {
            assert_eq!(key(&input), id);
            let m = direct(&track(&input)).unwrap();
            assert_eq!(m.provider, provider);
            assert_eq!(m.track_id, raw);
            assert!(!pinned(&m));
        }
    }
    for input in [VIDEO.to_owned(), format!("mfb:{VIDEO}")] {
        let m = direct(&track(&input)).unwrap();
        assert_eq!(m.provider, ProviderId::Youtube);
        assert_eq!(m.track_id, VIDEO);
    }
    assert_eq!(key(&format!("spotify:{CATALOG}")), CATALOG);
    assert_eq!(key("spotify:short"), "spotify:short");
}

#[test]
fn malformed_ids_do_not_become_direct_matches() {
    for id in [
        "src:SOUNDCLOUD:12x",
        "src:YOUTUBE:short",
        "src:AUDIUS:a/b",
        "src:BANDCAMP:",
        "src:VK:0_1",
        "src:VK:1_0",
        "src:UNKNOWN:1",
        CATALOG,
    ] {
        assert!(direct(&track(&format!("mfb:{id}"))).is_none(), "{id}");
    }
}

fn database() -> Connection {
    let c = Connection::open_in_memory().unwrap();
    for sql in drx_core::db::schema_statements().unwrap() {
        c.execute_batch(&sql).unwrap();
    }
    c
}

fn choose(c: &mut Connection, q: &AudioQuery, m: &ProviderMatch) {
    save(c, q, std::slice::from_ref(m), Some(m), true).unwrap();
}

#[test]
fn manual_choice_survives_late_search_then_can_be_replaced_and_reset() {
    let mut c = database();
    let mut q = AudioQuery::from_track(&track(CATALOG));
    q.artists = vec!["One".into(), "Two".into()];
    let first = direct(&track("src:SOUNDCLOUD:123")).unwrap();
    let stale = direct(&track("src:SOUNDCLOUD:456")).unwrap();
    let video = direct(&track(VIDEO)).unwrap();
    let other = direct(&track("src:AUDIUS:abc")).unwrap();
    let selected = |c: &Connection| {
        let mut stmt = c
            .prepare(
                "SELECT provider, providerTrackId, confidence, artists
            FROM audio_fallback_match WHERE catalogId=?1 AND selected=1",
            )
            .unwrap();
        stmt.query_map([CATALOG], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, f64>(2)?,
                r.get::<_, String>(3)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
    };
    let expected = vec![(
        "SOUNDCLOUD".to_owned(),
        "123".to_owned(),
        10.0,
        "One\u{1f}Two".to_owned(),
    )];
    save(
        &mut c,
        &q,
        std::slice::from_ref(&video),
        Some(&video),
        false,
    )
    .unwrap();
    choose(&mut c, &q, &first);
    assert_eq!(selected(&c), expected);
    save(
        &mut c,
        &q,
        &[stale, video.clone(), other.clone()],
        Some(&video),
        false,
    )
    .unwrap();
    assert_eq!(selected(&c), expected);
    let (_, rows) = read(&c, &format!("mfb:{CATALOG}")).unwrap();
    assert_eq!(rows.len(), 3);
    assert!(pinned(&rows[0]));
    assert_eq!(rows[0].track_id, "123");

    choose(&mut c, &q, &video);
    assert_eq!(
        selected(&c),
        vec![("YOUTUBE".into(), VIDEO.into(), 10.0, "One\u{1f}Two".into())]
    );
    let (_, rows) = read(&c, CATALOG).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows.iter().filter(|m| pinned(m)).count(), 1);
    save(&mut c, &q, &[], None, true).unwrap();
    assert!(selected(&c).is_empty());
    assert!(read(&c, CATALOG).unwrap().1.is_empty());
}

#[test]
fn mapped_video_uses_the_manual_catalog_mapping_for_pins() {
    let mut c = database();
    c.execute("INSERT INTO spotify_match (spotifyId,youtubeId,title,artist,matchScore,cachedAt,isManualOverride)
        VALUES ('other',?1,'Song','Artist',1,0,0), (?2,?1,'Song','Artist',0.5,0,1)", params![VIDEO,CATALOG]).unwrap();
    let (catalog, _) = read(&c, VIDEO).unwrap();
    assert_eq!(catalog, CATALOG);
    assert_eq!(related_keys(&c, CATALOG).unwrap(), [CATALOG, VIDEO]);
    assert_eq!(related_keys(&c, "other").unwrap(), ["other"]);
    assert_eq!(catalog_id(&c, &format!("mfb:{VIDEO}")), CATALOG);
    let mut q = AudioQuery::from_track(&track(VIDEO));
    q.catalog_id = Some(catalog);
    choose(&mut c, &q, &direct(&track("src:VK:-1_2")).unwrap());
    let rows = read(&c, VIDEO).unwrap().1;
    assert_eq!(rows.len(), 1);
    assert!(pinned(&rows[0]));
    assert_eq!(rows, read(&c, &format!("mfb:{CATALOG}")).unwrap().1);
    assert_eq!(
        c.query_row("SELECT catalogId FROM audio_fallback_match", [], |r| r
            .get::<_, String>(
            0
        ))
        .unwrap(),
        CATALOG
    );
}

struct Fake {
    choice: ProviderMatch,
    invalidated: Mutex<Vec<String>>,
}

impl Fake {
    fn new(id: &str) -> Arc<Self> {
        Arc::new(Self {
            choice: direct(&track(id)).unwrap(),
            invalidated: Mutex::default(),
        })
    }
}

#[async_trait::async_trait]
impl AudioProvider for Fake {
    fn id(&self) -> ProviderId {
        self.choice.provider
    }
    fn search_timeout(&self) -> Duration {
        Duration::from_secs(1)
    }
    async fn search(&self, q: &AudioQuery) -> Result<Option<ProviderMatch>, ProviderError> {
        Ok((!q.excluded.contains(&self.choice.track_id)).then(|| self.choice.clone()))
    }
    fn invalidate(&self, id: &str) {
        self.invalidated.lock().unwrap().push(id.into());
    }
    async fn stream(
        &self,
        _: &AudioQuery,
        m: &ProviderMatch,
    ) -> Result<Option<AudioStream>, ProviderError> {
        Ok(Some(AudioStream {
            url: format!("fake:{}", m.track_id),
            user_agent: None,
        }))
    }
}

#[test]
fn rejected_cached_url_is_refreshed_then_falls_back_and_caches_only_success() {
    // Playback uses a Handle from a blocking worker, so a separate worker
    // must keep the timer driver and concurrent provider lookups alive.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_time()
        .build()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let pb = Playback::new(
        drx_core::http::Http::new().unwrap(),
        runtime.handle().clone(),
        dir.path().to_owned(),
    );
    let sc = Fake::new("src:SOUNDCLOUD:123");
    let yt = Fake::new(VIDEO);
    *pb.providers.lock().unwrap() = vec![sc.clone(), yt];
    let item = Playable {
        track: track("mfb:src:SOUNDCLOUD:123"),
        url: Some("fake:old".into()),
    };
    assert_eq!(
        pb.with_stream(&item, |s, _| Ok(s.url.clone())).unwrap(),
        "fake:old"
    );
    let mut opened = Vec::new();
    let fallback = format!("fake:{VIDEO}");
    pb.with_stream(&item, |s, _| {
        opened.push(s.url.clone());
        if s.url == fallback {
            Ok(())
        } else {
            Err("refused".into())
        }
    })
    .unwrap();
    assert_eq!(opened, ["fake:old", "fake:123", fallback.as_str()]);
    assert_eq!(*sc.invalidated.lock().unwrap(), ["123", "123"]);
    let raw = Playable {
        track: track("src:SOUNDCLOUD:123"),
        url: item.url,
    };
    assert_eq!(
        pb.with_stream(&raw, |s, _| Ok(s.url.clone())).unwrap(),
        fallback
    );
}

fn player_fixture() -> (tempfile::TempDir, tokio::runtime::Runtime, Arc<Playback>) {
    let dir = tempfile::tempdir().unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_time()
        .build()
        .unwrap();
    let pb = Playback::new(
        drx_core::http::Http::new().unwrap(),
        rt.handle().clone(),
        dir.path().to_owned(),
    );
    *pb.providers.lock().unwrap() = vec![Fake::new("src:SOUNDCLOUD:123"), Fake::new(VIDEO)];
    *pb.store.lock().unwrap() =
        Some(drx_core::store::Store::open(&dir.path().join("song.db")).unwrap());
    (dir, rt, pb)
}

fn playable(id: &str) -> Playable {
    Playable {
        track: track(id),
        url: None,
    }
}

#[test]
fn same_expired_url_only_opens_once_and_midstream_recovery_skips_bad_match() {
    let (_dir, _rt, pb) = player_fixture();
    let item = playable("src:SOUNDCLOUD:123");
    pb.with_stream(&item, |_, _| Ok(())).unwrap();
    let mut tried = Vec::new();
    let good = format!("fake:{VIDEO}");
    let result = pb
        .with_stream(&item, |s, _| {
            tried.push(s.url.clone());
            if s.url == good {
                Ok(s.url.clone())
            } else {
                Err("invalid audio header".into())
            }
        })
        .unwrap();
    assert_eq!(tried, ["fake:123", good.as_str()]);
    assert_eq!(result, good);
    let broken = direct(&track(VIDEO)).unwrap();
    let url = pb
        .resolve_while(&item, || true, Some(&broken), |s, _| Ok(s.url.clone()))
        .unwrap();
    assert_eq!(url, "fake:123");
}

#[test]
fn skip_during_or_before_open_never_publishes_or_retries_the_stale_stream() {
    use std::cell::Cell;
    let (_dir, _rt, pb) = player_fixture();
    let item = playable(CATALOG);
    let live = Cell::new(false);
    let open_count = Cell::new(0);
    for success in [true, false] {
        assert!(
            pb.resolve_while(
                &item,
                || live.get(),
                None,
                |_, _| -> Result<(), String> { panic!("cancelled") }
            )
            .is_err()
        );
        live.set(true);
        assert!(
            pb.resolve_while(
                &item,
                || live.get(),
                None,
                |_, _| {
                    open_count.set(open_count.get() + 1);
                    live.set(false);
                    if success { Ok(()) } else { Err("stale".into()) }
                }
            )
            .is_err()
        );
        assert!(pb.resolved_streams.lock().unwrap().is_empty());
        assert!(pb.stored_matches(CATALOG).1.is_empty());
    }
    assert_eq!(open_count.get(), 2);
}

#[test]
fn selection_during_a_lookup_cannot_repopulate_the_cache_after_an_auto_reset() {
    let (_dir, _rt, pb) = player_fixture();
    let item = playable(CATALOG);
    pb.with_stream(&item, |_, _| {
        pb.choice_revision.fetch_add(1, Ordering::AcqRel);
        Ok(())
    })
    .unwrap();
    assert!(pb.resolved_streams.lock().unwrap().is_empty());
    assert!(pb.stored_matches(CATALOG).1.is_empty());
}

#[test]
fn changing_another_tracks_version_preserves_the_prepared_queue_and_paused_position() {
    let (_dir, _rt, pb) = player_fixture();
    let a = playable(VIDEO);
    let b = playable("src:SOUNDCLOUD:123");
    pb.with_stream(&a, |_, _| Ok(())).unwrap();
    pb.with_stream(&b, |_, _| Ok(())).unwrap();
    pb.restore(vec![a, b.clone()], 0, 12.5);
    *pb.prep.lock().unwrap() = Some(crate::playback::Prep {
        after: 1,
        index: 1,
        track_id: b.track.id.clone(),
        fade: false,
        queued: None,
        ready: None,
    });
    pb.apply_choice(&[CATALOG.into(), VIDEO.into()]);
    assert!(!pb.now.borrow().playing);
    assert_eq!(pb.pending_start(), Some(12.5));
    assert!(pb.player.lock().unwrap().is_none());
    assert!(pb.prep.lock().unwrap().is_some());
    {
        let cache = pb.resolved_streams.lock().unwrap();
        assert_eq!(cache.len(), 1);
        assert!(cache.contains_key(&b.track.id));
    }
    pb.apply_choice(&[b.track.id]);
    assert!(pb.prep.lock().unwrap().is_none());
    assert!(pb.resolved_streams.lock().unwrap().is_empty());
}

#[test]
fn prefetch_does_not_publish_unopened_matches_or_run_on_pause() {
    let (_dir, rt, pb) = player_fixture();
    pb.restore(vec![playable(VIDEO), playable(CATALOG)], 0, 0.0);
    pb.trigger_prefetch();
    assert!(pb.prefetch.lock().unwrap().is_none());
    pb.now.send_modify(|n| n.playing = true);
    pb.hold_next.store(true, Ordering::Release);
    pb.trigger_prefetch();
    assert!(pb.prefetch.lock().unwrap().is_none());
    pb.hold_next.store(false, Ordering::Release);
    pb.trigger_prefetch();
    let job = pb.prefetch.lock().unwrap().take().unwrap();
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), job)
            .await
            .unwrap()
            .unwrap()
    });
    assert!(pb.hint.lock().unwrap().is_some());
    assert!(pb.resolved_streams.lock().unwrap().is_empty());
    assert!(pb.stored_matches(CATALOG).1.is_empty());
    pb.with_stream(&playable(CATALOG), |_, _| Ok(())).unwrap();
    assert!(pb.hint.lock().unwrap().is_none());
    assert!(pb.resolved_streams.lock().unwrap().contains_key(CATALOG));
    assert_eq!(pb.stored_matches(CATALOG).1.len(), 1);
}

#[test]
fn queue_windows_keep_absolute_and_relative_positions_distinct() {
    let (_dir, _rt, pb) = player_fixture();
    assert!(pb.queue_window(0, 201).0.is_empty());
    pb.restore((0..10000).map(|i| playable(&i.to_string())).collect(), 9000, 0.0);
    assert_eq!(pb.queue_position(), (9000, 10000));
    let (panel, cursor, more) = pb.queue_window(0, 201);
    assert_eq!((panel.len(), cursor, more), (201, 0, 799));
    assert_eq!(panel[0].id, "9000");
    assert_eq!(panel[200].id, "9200");
    let (saved, cursor, more) = pb.queue_window(500, 2000);
    assert_eq!((saved.len(), cursor, more), (2000, 1000, 0));
    assert_eq!(saved[cursor].id, "9000");
    assert_eq!(pb.queue_window(0, 1).0.len(), 1);
}
