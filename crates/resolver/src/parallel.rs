//! Race ready providers once and return the winner followed by fallback matches.

use crate::provider::{AudioProvider, AudioQuery, ProviderId, ProviderMatch};
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinSet;
use tokio::time::Instant;

pub const CONFIDENCE_MARGIN: f64 = 0.15;
pub const STRONG_MATCH: f64 = 0.82;
pub const AUTO_INSTANT_MATCH: f64 = 0.82;
pub const LOW_KBPS: u32 = 120;
pub const AUTO_LOW_GRACE: Duration = Duration::from_millis(300);
pub const AUTO_CONFIDENCE_MARGIN: f64 = 0.05;
pub const SOFT_DEADLINE: Duration = Duration::from_millis(700);
pub const HARD_DEADLINE: Duration = Duration::from_millis(4_000);

const QUALITY_DEADLINE: Duration = Duration::from_millis(1200);

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum PickMode {
    #[default]
    Auto,
    Speed,
    Quality,
}

#[derive(Debug, Clone)]
pub struct Outcome {
    pub winner: Option<ProviderMatch>,
    /// Every match seen (winner included), best first.
    pub matches: Vec<ProviderMatch>,
    pub report: Vec<String>,
    pub elapsed: Duration,
}

/// Comparably confident matches in the user's order, then the weaker ones by confidence (SPEED order).
pub fn preferred(m: &[ProviderMatch], rank: &impl Fn(ProviderId) -> usize) -> Vec<ProviderMatch> {
    let mut matches = m.to_vec();
    sort_matches(&mut matches, rank, None);
    matches
}

/// The most exact matches first, best quality among them, the user's order breaking ties (AUTO order).
pub fn by_quality(
    m: &[ProviderMatch],
    rank: &impl Fn(ProviderId) -> usize,
    margin: f64,
) -> Vec<ProviderMatch> {
    let mut matches = m.to_vec();
    sort_matches(&mut matches, rank, Some(margin));
    matches
}

// None uses provider priority alone within the Speed confidence band.
fn sort_matches(
    m: &mut [ProviderMatch],
    rank: &impl Fn(ProviderId) -> usize,
    quality_margin: Option<f64>,
) {
    let Some(best) = m.iter().map(|x| x.confidence).reduce(f64::max) else {
        return;
    };
    let cutoff = best - quality_margin.unwrap_or(CONFIDENCE_MARGIN);
    m.sort_by(
        |a, b| match (a.confidence >= cutoff, b.confidence >= cutoff) {
            (true, true) => quality_margin
                .map(|_| b.expected_kbps().cmp(&a.expected_kbps()))
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| rank(a.provider).cmp(&rank(b.provider))),
            (false, false) => b.confidence.total_cmp(&a.confidence),
            (a, b) => b.cmp(&a),
        },
    );
}
enum Answer {
    Found(ProviderMatch, Duration),
    Miss(ProviderId, Duration),
    Failed(ProviderId, Duration, String),
}

pub async fn resolve(
    q: &AudioQuery,
    providers: &[Arc<dyn AudioProvider>],
    order: &[ProviderId],
) -> Outcome {
    resolve_with_mode(q, providers, order, PickMode::Auto).await
}

pub async fn resolve_with_mode(
    q: &AudioQuery,
    providers: &[Arc<dyn AudioProvider>],
    order: &[ProviderId],
    mode: PickMode,
) -> Outcome {
    let start = Instant::now();
    let rank = |id: ProviderId| {
        order
            .iter()
            .position(|o| *o == id)
            .unwrap_or(order.len() + id as usize)
    };
    // Dropping the set aborts outstanding searches even if the caller cancels us.
    let mut searches = JoinSet::new();
    let mut pending = Vec::new();
    for p in providers.iter().filter(|p| p.is_ready()) {
        let id = p.id();
        pending.push(id);
        let (p, q) = (Arc::clone(p), q.clone());
        // Reserve providers are rarely needed. Starting them a little later saves
        // their requests on a fast primary hit. Moving one to the top opts it in.
        let reserve = matches!(id, ProviderId::Bandcamp | ProviderId::Audius)
            && pending.len() > 1
            && rank(id) >= 2
            && mode != PickMode::Quality;
        searches.spawn(async move {
            if reserve {
                tokio::time::sleep(Duration::from_millis(320)).await;
            }
            let limit = p.search_timeout();
            match tokio::time::timeout(limit, p.search(&q)).await {
                Err(_) => Answer::Failed(id, start.elapsed(), format!("timeout {limit:?}")),
                Ok(Ok(Some(m))) => Answer::Found(m, start.elapsed()),
                Ok(Ok(None)) => Answer::Miss(id, start.elapsed()),
                Ok(Err(e)) => Answer::Failed(id, start.elapsed(), e.0),
            }
        });
    }
    if pending.is_empty() {
        return Outcome {
            winner: None,
            matches: vec![],
            report: vec!["no source is ready".into()],
            elapsed: Duration::ZERO,
        };
    }
    let mut found: Vec<ProviderMatch> = Vec::new();
    let mut report = Vec::new();
    let margin = (mode != PickMode::Speed).then_some(AUTO_CONFIDENCE_MARGIN);
    while !searches.is_empty() {
        let until = match found.first() {
            None => HARD_DEADLINE,
            Some(best) => {
                let higher_pending = pending.iter().any(|p| rank(*p) < rank(best.provider));
                let better_audio = |kbps| pending.iter().any(|p| p.typical_kbps() > kbps);
                match mode {
                    PickMode::Speed => {
                        if best.confidence >= STRONG_MATCH && !higher_pending {
                            break;
                        }
                        SOFT_DEADLINE
                    }
                    PickMode::Quality => {
                        if best.confidence >= STRONG_MATCH && !better_audio(best.expected_kbps()) {
                            break;
                        }
                        QUALITY_DEADLINE
                    }
                    PickMode::Auto if best.confidence >= AUTO_INSTANT_MATCH => {
                        if best.expected_kbps() >= LOW_KBPS
                            || pending.iter().all(|p| p.typical_kbps() < LOW_KBPS)
                        {
                            break;
                        }
                        AUTO_LOW_GRACE
                    }
                    PickMode::Auto => {
                        // Auto historically falls back to provider priority for doubtful hits.
                        let max = found
                            .iter()
                            .map(|m| m.confidence)
                            .fold(f64::NEG_INFINITY, f64::max);
                        if let Some(first) = found
                            .iter()
                            .filter(|m| m.confidence >= max - CONFIDENCE_MARGIN)
                            .min_by_key(|m| rank(m.provider))
                        {
                            let higher = pending.iter().any(|p| rank(*p) < rank(first.provider));
                            if (first.confidence >= STRONG_MATCH && !higher)
                                || (start.elapsed() >= SOFT_DEADLINE
                                    && (first.confidence >= STRONG_MATCH || !higher))
                            {
                                sort_matches(&mut found, &rank, None);
                                break;
                            }
                        }
                        if higher_pending {
                            HARD_DEADLINE
                        } else {
                            SOFT_DEADLINE
                        }
                    }
                }
            }
        };
        let deadline = start + until.min(HARD_DEADLINE);
        if Instant::now() >= deadline {
            break;
        }
        let a = match tokio::time::timeout_at(deadline, searches.join_next()).await {
            Ok(Some(Ok(a))) => a,
            Ok(Some(Err(e))) => {
                report.push(format!("search task failed: {e}"));
                continue;
            }
            _ => break,
        };
        match a {
            Answer::Found(m, t) => {
                report.push(format!(
                    "{} ✔ {}ms '{} – {}' ({:.2}, ~{} kbps)",
                    m.provider.name(),
                    t.as_millis(),
                    m.artist,
                    m.title,
                    m.confidence,
                    m.expected_kbps()
                ));
                pending.retain(|p| *p != m.provider);
                found.push(m);
                sort_matches(&mut found, &rank, margin);
            }
            Answer::Miss(id, t) => {
                report.push(format!("{} – no match {}ms", id.name(), t.as_millis()));
                pending.retain(|p| *p != id);
            }
            Answer::Failed(id, t, why) => {
                report.push(format!("{} ✘ {}ms {why}", id.name(), t.as_millis()));
                pending.retain(|p| *p != id);
            }
        }
    }
    drop(searches);
    for p in &pending {
        report.push(format!("{} … not waited for", p.name()));
    }
    Outcome {
        winner: found.first().cloned(),
        matches: found,
        report,
        elapsed: start.elapsed(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{AudioStream, ProviderError};

    struct Fake {
        id: ProviderId,
        delay: Duration,
        conf: Option<f64>,
    }

    #[async_trait::async_trait]
    impl AudioProvider for Fake {
        fn id(&self) -> ProviderId {
            self.id
        }
        fn search_timeout(&self) -> Duration {
            Duration::from_secs(5)
        }
        async fn search(&self, _q: &AudioQuery) -> Result<Option<ProviderMatch>, ProviderError> {
            tokio::time::sleep(self.delay).await;
            Ok(self.conf.map(|c| ProviderMatch {
                provider: self.id,
                track_id: "x".into(),
                title: "t".into(),
                artist: "a".into(),
                duration_ms: None,
                confidence: c,
                quality_kbps: None,
            }))
        }
        async fn stream(
            &self,
            _q: &AudioQuery,
            _m: &ProviderMatch,
        ) -> Result<Option<AudioStream>, ProviderError> {
            Ok(None)
        }
    }

    fn q() -> AudioQuery {
        AudioQuery {
            catalog_id: None,
            title: "t".into(),
            artists: vec!["a".into()],
            album: None,
            duration_ms: 0,
            isrc: None,
            excluded: vec![],
        }
    }

    #[tokio::test(start_paused = true)]
    async fn exact_match_plays_without_waiting_for_slower_sources() {
        let p: Vec<Arc<dyn AudioProvider>> = vec![
            Arc::new(Fake {
                id: ProviderId::Vk,
                delay: Duration::from_millis(100),
                conf: Some(0.99),
            }),
            Arc::new(Fake {
                id: ProviderId::Soundcloud,
                delay: Duration::from_secs(4),
                conf: Some(0.99),
            }),
        ];
        let o = resolve(&q(), &p, &crate::provider::DEFAULT_ORDER).await;
        assert_eq!(o.winner.unwrap().provider, ProviderId::Vk);
        assert!(o.elapsed < Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn doubtful_match_waits_for_better_ranked_source() {
        // SoundCloud ranks above VK; VK's doubtful 0.7 must not end the race while SoundCloud searches.
        let p: Vec<Arc<dyn AudioProvider>> = vec![
            Arc::new(Fake {
                id: ProviderId::Vk,
                delay: Duration::from_millis(100),
                conf: Some(0.7),
            }),
            Arc::new(Fake {
                id: ProviderId::Soundcloud,
                delay: Duration::from_secs(3),
                conf: Some(0.98),
            }),
        ];
        let o = resolve(&q(), &p, &crate::provider::DEFAULT_ORDER).await;
        assert_eq!(o.winner.unwrap().provider, ProviderId::Soundcloud);
        assert_eq!(o.matches.len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_found() {
        let p: Vec<Arc<dyn AudioProvider>> = vec![Arc::new(Fake {
            id: ProviderId::Vk,
            delay: Duration::from_millis(10),
            conf: None,
        })];
        assert!(
            resolve(&q(), &p, &crate::provider::DEFAULT_ORDER)
                .await
                .winner
                .is_none()
        );
    }

    fn source(id: ProviderId, ms: u64) -> Arc<dyn AudioProvider> {
        Arc::new(Fake {
            id,
            delay: Duration::from_millis(ms),
            conf: Some(0.99),
        })
    }

    #[tokio::test(start_paused = true)]
    async fn speed_respects_priority_but_limits_waiting() {
        use ProviderId::{Soundcloud, Vk};
        for (delay, expected) in [(200, Soundcloud), (900, Vk)] {
            let p = [source(Vk, 50), source(Soundcloud, delay)];
            let o = resolve_with_mode(&q(), &p, &[Soundcloud, Vk], PickMode::Speed).await;
            assert_eq!(o.winner.as_ref(), o.matches.first());
            assert_eq!(o.matches[0].provider, expected);
            assert!(o.elapsed <= SOFT_DEADLINE + Duration::from_millis(2));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn quality_waits_for_an_upgrade_only_until_its_deadline() {
        use ProviderId::{Soundcloud, Vk};
        for (delay, expected) in [(900, Vk), (1800, Soundcloud)] {
            let p = [source(Soundcloud, 50), source(Vk, delay)];
            let o = resolve_with_mode(&q(), &p, &[Soundcloud, Vk], PickMode::Quality).await;
            assert_eq!(o.winner.as_ref(), o.matches.first());
            assert_eq!(o.matches[0].provider, expected);
            assert!(
                o.elapsed
                    <= Duration::from_millis(delay).min(QUALITY_DEADLINE)
                        + Duration::from_millis(2)
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_and_hard_deadline_release_searches() {
        let p = [source(ProviderId::Vk, 5000)];
        let query = q();
        assert!(
            tokio::time::timeout(Duration::from_millis(10), resolve(&query, &p, &[]))
                .await
                .is_err()
        );
        tokio::task::yield_now().await;
        assert_eq!(Arc::strong_count(&p[0]), 1);
        let o = resolve(&query, &p, &[]).await;
        assert!(o.winner.is_none());
        assert!(
            o.elapsed >= HARD_DEADLINE && o.elapsed < HARD_DEADLINE + Duration::from_millis(10)
        );
    }
}
