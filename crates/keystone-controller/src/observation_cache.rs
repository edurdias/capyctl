//! ADR 0046 P3 / T59: passive scalar observations, never a sampler.
use crate::coordinator::{ObservationFuture, ResidentObservationFuture, ServiceObservation};
use keystone_domain::resources::MemoryObservation;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};

/// Last successful observations in this controller incarnation. No processes,
/// credentials or durable schema; bounded independently of source behavior.
#[derive(Default)]
pub struct ObservationCache {
    values: RwLock<BTreeMap<(String, String), CachedMemoryObservation>>,
}

struct CachedMemoryObservation {
    memory: MemoryObservation,
    outside_use_bytes: Option<u64>,
}
impl ObservationCache {
    pub fn record(&self, host: &str, samples: &[MemoryObservation]) {
        let Ok(mut values) = self.values.write() else {
            return;
        };
        for sample in samples {
            if sample.capacity_bytes <= 0
                || sample.available_bytes < 0
                || sample.available_bytes > sample.capacity_bytes
                || sample.sampled_at_ms <= 0
            {
                continue;
            }
            let key = (host.to_owned(), sample.domain.clone());
            if values
                .get(&key)
                .is_some_and(|old| old.memory.sampled_at_ms > sample.sampled_at_ms)
                || (!values.contains_key(&key) && values.len() >= 4096)
            {
                continue;
            }
            values.insert(
                key,
                CachedMemoryObservation {
                    memory: MemoryObservation {
                        domain: sample.domain.clone(),
                        capacity_bytes: sample.capacity_bytes,
                        available_bytes: sample.available_bytes,
                        sampled_at_ms: sample.sampled_at_ms,
                        outside_processes: None,
                    },
                    outside_use_bytes: outside_use(sample),
                },
            );
        }
    }
    /// Atomically read each retained memory sample with its outside-use scalar.
    /// `None` is unavailable, not zero; attribution shares the sample's age.
    pub fn for_host(&self, host: &str) -> Vec<(MemoryObservation, Option<u64>)> {
        self.values
            .read()
            .map(|values| {
                values
                    .range((host.to_owned(), String::new())..)
                    .take_while(|((id, _), _)| id == host)
                    .map(|(_, value)| (value.memory.clone(), value.outside_use_bytes))
                    .collect()
            })
            .unwrap_or_default()
    }
}

// ADR 0046 / T59: qualification is the sampler's responsibility. Numeric
// validation cannot prove complete, non-overlapping physical attribution.
fn outside_use(sample: &MemoryObservation) -> Option<u64> {
    let outside = sample
        .outside_processes
        .as_ref()
        .filter(|outside| outside.complete)?;
    let mut bytes = 0_u64;
    for (index, process) in outside.processes.iter().enumerate() {
        if process.pid == 0
            || outside.processes[..index]
                .iter()
                .any(|old| old.pid == process.pid)
        {
            return None;
        }
        bytes = bytes.checked_add(process.bytes)?;
    }
    if let Some(remainder) = &outside.remainder {
        if remainder.count == 0 || remainder.bytes == 0 {
            return None;
        }
        bytes = bytes.checked_add(remainder.bytes)?;
    }
    (bytes <= u64::try_from(sample.capacity_bytes).ok()?).then_some(bytes)
}

pub(crate) struct CachedObservation {
    pub source: Arc<dyn ServiceObservation>,
    pub cache: Arc<ObservationCache>,
}
impl ServiceObservation for CachedObservation {
    fn observe(&self, host: String) -> ObservationFuture {
        let future = self.source.observe(host.clone());
        let cache = self.cache.clone();
        Box::pin(async move {
            let samples = future.await?;
            cache.record(&host, &samples);
            Ok(samples)
        })
    }
    fn observe_with_residents(&self, host: String) -> ResidentObservationFuture {
        let future = self.source.observe_with_residents(host.clone());
        let cache = self.cache.clone();
        Box::pin(async move {
            let (samples, residents) = future.await?;
            cache.record(&host, &samples);
            Ok((samples, residents))
        })
    }
    fn eligible_hosts(&self) -> Option<BTreeSet<String>> {
        self.source.eligible_hosts()
    }
    fn ineligible_hosts(&self) -> BTreeMap<String, String> {
        self.source.ineligible_hosts()
    }
    fn online_hosts(&self) -> Option<BTreeSet<String>> {
        self.source.online_hosts()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Reader(Arc<AtomicUsize>);
    impl ServiceObservation for Reader {
        fn observe(&self, _: String) -> ObservationFuture {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(vec![sample(1000)]) })
        }
        fn eligible_hosts(&self) -> Option<BTreeSet<String>> {
            Some(BTreeSet::from(["host".into()]))
        }
    }
    fn sample(time: i64) -> MemoryObservation {
        MemoryObservation {
            domain: "system".into(),
            capacity_bytes: 100,
            available_bytes: 40,
            sampled_at_ms: time,
            outside_processes: Some(keystone_domain::resources::OutsideProcesses {
                complete: true,
                processes: vec![],
                remainder: None,
            }),
        }
    }
    // T59: both existing observation methods refresh the cache, but cache
    // reads have no source call. Eligibility remains the source's decision.
    #[tokio::test]
    async fn cache_is_passive_and_both_observation_paths_refresh_it() {
        let count = Arc::new(AtomicUsize::new(0));
        let cache = Arc::new(ObservationCache::default());
        let observed = CachedObservation {
            source: Arc::new(Reader(count.clone())),
            cache: cache.clone(),
        };
        assert!(cache.for_host("host").is_empty());
        assert_eq!(count.load(Ordering::SeqCst), 0);
        observed.observe("host".into()).await.unwrap();
        observed
            .observe_with_residents("host".into())
            .await
            .unwrap();
        assert_eq!(count.swap(0, Ordering::SeqCst), 2);
        for _ in 0..3 {
            let values = cache.for_host("host");
            assert_eq!(values.len(), 1);
            assert_eq!(values[0].0.sampled_at_ms, 1000);
            assert_eq!(values[0].1, Some(0));
            assert!(values[0].0.outside_processes.is_none());
        }
        assert_eq!(count.load(Ordering::SeqCst), 0);
        assert_eq!(
            observed.eligible_hosts(),
            Some(BTreeSet::from(["host".into()]))
        );
    }
    // T59: old/missing/invalid samples do not erase last evidence or invent
    // a zero observation. A restart constructs an empty in-memory cache.
    #[test]
    fn cache_keeps_last_valid_sample_without_persisting_it() {
        let cache = ObservationCache::default();
        cache.record("host", &[sample(1000)]);
        cache.record("host", &[sample(900)]);
        cache.record("host", &[]);
        cache.record(
            "host",
            &[MemoryObservation {
                available_bytes: -1,
                ..sample(2000)
            }],
        );
        assert_eq!(cache.for_host("host")[0].0.sampled_at_ms, 1000);
        assert!(cache.for_host("other").is_empty());
        assert!(ObservationCache::default().for_host("host").is_empty());
    }

    // T59 / ADR 0046: an explicit qualified zero differs from missing or
    // incomplete diagnostics, even when all three have empty process lists.
    #[test]
    fn outside_use_distinguishes_qualified_zero_from_unavailable() {
        let cache = ObservationCache::default();
        let zero = sample(1000);
        let mut incomplete = sample(1000);
        incomplete.domain = "incomplete".into();
        incomplete.outside_processes.as_mut().unwrap().complete = false;
        let missing = MemoryObservation {
            domain: "missing".into(),
            outside_processes: None,
            ..sample(1000)
        };
        cache.record("host", &[zero, incomplete, missing]);
        assert_eq!(
            cache
                .for_host("host")
                .into_iter()
                .map(|(sample, outside)| (sample.domain, outside))
                .collect::<BTreeMap<_, _>>(),
            BTreeMap::from([
                ("incomplete".into(), None),
                ("missing".into(), None),
                ("system".into(), Some(0)),
            ])
        );
    }

    fn holder(pid: u32, bytes: u64) -> keystone_domain::resources::OutsideProcess {
        keystone_domain::resources::OutsideProcess {
            pid,
            bytes,
            name: Some("private-process".into()),
            keystone_state_dir: Some("/private/owner".into()),
            other_keystone: true,
        }
    }

    // T59 / ADR 0046: retain only one aggregate, including the bounded
    // remainder exactly once, without retaining any process metadata.
    #[test]
    fn outside_use_reduces_the_bounded_remainder_without_process_retention() {
        let cache = ObservationCache::default();
        let mut observed = sample(1000);
        let outside = observed.outside_processes.as_mut().unwrap();
        outside.processes = vec![holder(11, 20), holder(12, 15)];
        outside.remainder = Some(keystone_domain::resources::OutsideProcessRemainder {
            count: 3,
            bytes: 25,
        });
        cache.record("host", &[observed]);
        let retained = cache.for_host("host");
        assert_eq!(retained[0].1, Some(60));
        assert!(retained[0].0.outside_processes.is_none());
        let values = cache.values.read().unwrap();
        let stored = values.get(&("host".into(), "system".into())).unwrap();
        assert!(stored.memory.outside_processes.is_none());
        assert_eq!(stored.outside_use_bytes, Some(60));
    }

    // T59 / ADR 0046: malformed/overlapping attribution never establishes a
    // number, while valid capacity/free evidence remains usable.
    #[test]
    fn invalid_outside_attribution_is_unavailable() {
        use keystone_domain::resources::OutsideProcessRemainder;
        let invalid = [
            (vec![holder(0, 1)], None),
            (vec![holder(1, 20), holder(1, 20)], None),
            (vec![holder(1, 101)], None),
            (vec![holder(1, u64::MAX), holder(2, 1)], None),
            (vec![], Some(OutsideProcessRemainder { count: 0, bytes: 1 })),
            (vec![], Some(OutsideProcessRemainder { count: 1, bytes: 0 })),
            (
                vec![holder(1, 1)],
                Some(OutsideProcessRemainder {
                    count: 1,
                    bytes: u64::MAX,
                }),
            ),
        ];
        for (processes, remainder) in invalid {
            let cache = ObservationCache::default();
            let mut observed = sample(1000);
            let outside = observed.outside_processes.as_mut().unwrap();
            outside.processes = processes;
            outside.remainder = remainder;
            cache.record("host", &[observed]);
            assert_eq!(cache.for_host("host").len(), 1);
            assert_eq!(cache.for_host("host")[0].1, None);
        }
    }

    // T59 / ADR 0046: aggregation and observation advance together. Missing
    // samples preserve age, but a new unqualified sample must not keep old bytes.
    #[test]
    fn outside_use_tracks_only_the_retained_memory_sample() {
        let cache = ObservationCache::default();
        let mut observed = sample(1000);
        observed.outside_processes.as_mut().unwrap().processes = vec![holder(1, 20)];
        cache.record("host", &[observed]);
        cache.record("host", &[sample(900)]);
        cache.record("host", &[]);
        cache.record(
            "host",
            &[MemoryObservation {
                available_bytes: -1,
                ..sample(2000)
            }],
        );
        let retained = cache.for_host("host");
        assert_eq!(retained[0].1, Some(20));
        assert_eq!(retained[0].0.sampled_at_ms, 1000);
        cache.record(
            "host",
            &[MemoryObservation {
                outside_processes: None,
                ..sample(2000)
            }],
        );
        let current = cache.for_host("host");
        assert_eq!(current[0].1, None);
        assert_eq!(current[0].0.sampled_at_ms, 2000);
        assert_eq!(retained[0].1, Some(20));
        assert_eq!(retained[0].0.sampled_at_ms, 1000);
    }
}
