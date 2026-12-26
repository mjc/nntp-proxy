//! Article missing-state tracking across provider slots.
//!
//! A bitset records which provider slots returned `430` for an article. The
//! cache stores this state across requests; retry loops keep a separate copy
//! for the current request.
//!
//! # NNTP response semantics
//!
//! A `430` ("No Such Article") response marks the provider slot as missing until
//! that negative fact expires or the cache entry is replaced. A hybrid cache
//! entry can retain its payload after an expired missing bit has been cleared.
//!
//! Servers can return false-positive `2xx` responses, so this type records only
//! misses.
//!
//! Availability uses `usize` bitmaps, so local retry checks remain compact while
//! allowing the backend count to grow with the target word size.

use super::{AvailabilityMask, AvailabilitySlot};
use crate::types::BackendId;

/// Maximum number of backends supported by `ArticleAvailability` bitset.
///
/// This is deliberately a fixed `usize` bitmap. It used to be u8; it is wider
/// now because I am tired of being harassed by shitty robots about 8 backends.
pub const MAX_BACKENDS: usize = BackendId::MAX_COUNT;

/// Status of a provider slot for a specific article.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendStatus {
    /// Backend hasn't been checked yet
    Unknown,
    /// Backend was checked and returned 430 (doesn't have article)
    Missing,
}

/// Track which provider slots are known not to have a specific article.
///
/// Each bit in the `usize` bitset represents a provider slot that returned `430`.
///
/// # Example with 2 provider slots
/// - Initial state: `missing=00` (no provider slot is known missing)
/// - After provider slot 0 returns 430: `missing=01` (slot 0 doesn't have it)
/// - If both return 430: `missing=11` (all configured provider slots exhausted)
///
/// # Usage
///
/// Cache entries retain these bits across requests to avoid querying providers
/// known to be missing an article. Only a `430` response sets a missing bit.
///
/// Each ARTICLE retry loop starts with a fresh instance and records provider
/// slots that return `430`. It stops when all configured slots are exhausted
/// or a request succeeds.
///
/// # Concurrency
/// Cache entries store this value directly. Memory-cache updates use atomic
/// per-key merge operations, and hybrid-cache updates use per-key locks before
/// replacing an entry. Request-local retry state owns a separate copy, then
/// records each 430 fact directly to the cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArticleAvailability {
    /// Bitset of backends that DON'T have this article (returned 430)
    missing: usize,
}

impl ArticleAvailability {
    /// Start with every provider slot eligible to be tried.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { missing: 0 }
    }

    /// Record that a backend returned 430 (doesn't have the article).
    ///
    /// The backend should not be retried while this negative fact is valid.
    /// Later positive observations do not clear the bit; cache expiry handling
    /// can clear it independently of the payload.
    ///
    #[inline]
    pub fn record_missing_slot(&mut self, slot: AvailabilitySlot) -> &mut Self {
        self.missing |= slot.bit();
        self
    }

    /// Check if a provider slot is known to be missing (returned 430).
    ///
    #[inline]
    #[must_use]
    pub fn is_missing_slot(&self, slot: AvailabilitySlot) -> bool {
        self.missing & slot.bit() != 0
    }

    #[inline]
    #[must_use]
    pub(crate) fn should_try_slot(&self, slot: AvailabilitySlot) -> bool {
        !self.is_missing_slot(slot)
    }

    /// Get the raw missing bitset for debugging
    #[inline]
    #[must_use]
    pub const fn missing_bits(&self) -> usize {
        self.missing
    }

    /// Check if every configured provider slot returned an authoritative 430.
    ///
    /// The mask is supplied by the router's identity layout. It must not be
    /// reconstructed from a transport backend count because several backend
    /// entries may share one provider slot.
    ///
    #[inline]
    #[must_use]
    pub fn all_exhausted(&self, configured: AvailabilityMask) -> bool {
        self.missing & configured.bits() == configured.bits()
    }

    /// Reconstruct from stored negative bits.
    #[inline]
    #[must_use]
    pub(crate) const fn from_missing_bits(missing: usize) -> Self {
        Self { missing }
    }

    /// Return whether at least one provider slot has a recorded `430`.
    #[inline]
    #[must_use]
    pub const fn has_availability_info(&self) -> bool {
        self.missing != 0
    }

    /// Query provider-slot availability status.
    ///
    #[inline]
    #[must_use]
    pub fn status(&self, slot: AvailabilitySlot) -> BackendStatus {
        let mask = slot.bit();
        if self.missing & mask != 0 {
            BackendStatus::Missing
        } else {
            BackendStatus::Unknown
        }
    }
}

impl Default for ArticleAvailability {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::super::availability_identity::AvailabilityIdentity;
    use super::*;
    use crate::cache::AvailabilityLayout;
    use crate::config::Server;
    use crate::types::Port;

    fn provider_mask(count: usize) -> AvailabilityMask {
        let slots = (0..count)
            .map(|index| AvailabilitySlot::new(index).unwrap())
            .collect::<Vec<_>>();
        AvailabilityMask::from_slots(&slots)
    }
    use crate::types::BackendId;

    #[test]
    fn test_backend_availability_basic() {
        let mut avail = ArticleAvailability::new();
        let b0 = AvailabilitySlot::new(0).unwrap();
        let b1 = AvailabilitySlot::new(1).unwrap();

        // Default: assume all backends have it
        assert!(avail.should_try_slot(b0));
        assert!(avail.should_try_slot(b1));

        // Record b0 as missing (returned 430)
        avail.record_missing_slot(b0);
        assert!(!avail.should_try_slot(b0)); // Should not try again
        assert!(avail.should_try_slot(b1)); // Still should try

        // Record b1 as missing too
        avail.record_missing_slot(b1);
        assert!(!avail.should_try_slot(b1));
    }

    #[test]
    fn missing_backend_is_not_eligible() {
        let mut avail = ArticleAvailability::new();
        let b0 = AvailabilitySlot::new(0).unwrap();

        // First mark as missing
        avail.record_missing_slot(b0);
        assert!(avail.is_missing_slot(b0));

        assert!(avail.is_missing_slot(b0));
    }

    #[test]
    fn success_observation_does_not_change_availability() {
        let mut cache_state = ArticleAvailability::new();
        let b0 = AvailabilitySlot::new(0).unwrap();
        let b1 = AvailabilitySlot::new(1).unwrap();

        cache_state.record_missing_slot(b0);
        cache_state.record_missing_slot(b1);
        assert!(cache_state.is_missing_slot(b0));
        assert!(cache_state.is_missing_slot(b1));

        let fresh = ArticleAvailability::new();
        assert!(!fresh.is_missing_slot(b0));

        assert_eq!(cache_state.missing_bits(), 0b11);
    }

    #[test]
    fn test_backend_availability_all_exhausted() {
        let mut avail = ArticleAvailability::new();

        // None missing yet
        assert!(!avail.all_exhausted(provider_mask(2)));
        assert!(!avail.all_exhausted(provider_mask(3)));

        // Record backends 0 and 1 as missing
        avail.record_missing_slot(AvailabilitySlot::new(0).unwrap());
        avail.record_missing_slot(AvailabilitySlot::new(1).unwrap());

        // All 2 backends exhausted
        assert!(avail.all_exhausted(provider_mask(2)));

        // But not all 3 backends (backend 2 still untried)
        assert!(!avail.all_exhausted(provider_mask(3)));
    }

    #[test]
    fn identical_host_port_account_and_tier_share_slot_ignoring_password() {
        let servers = [
            Server::builder("news.example", Port::try_new(119).unwrap())
                .username("reader")
                .password("one")
                .tier(0)
                .build()
                .unwrap(),
            Server::builder("news.example", Port::try_new(119).unwrap())
                .username("reader")
                .password("two")
                .tier(0)
                .build()
                .unwrap(),
        ];
        let layout = AvailabilityLayout::from_servers(&servers).unwrap();

        assert_eq!(
            layout.slot_for_backend(BackendId::from_index(0)),
            layout.slot_for_backend(BackendId::from_index(1))
        );
        assert_eq!(layout.identity_count(), 1);
    }

    #[test]
    fn host_identity_canonicalizes_dns_case_and_trailing_dot() {
        let servers = [
            Server::builder("News.Example", Port::try_new(119).unwrap())
                .build()
                .unwrap(),
            Server::builder("news.example.", Port::try_new(119).unwrap())
                .build()
                .unwrap(),
        ];
        let layout = AvailabilityLayout::from_servers(&servers).unwrap();

        assert_eq!(
            layout.slot_for_backend(BackendId::from_index(0)),
            layout.slot_for_backend(BackendId::from_index(1))
        );
        assert_eq!(layout.identity_count(), 1);
    }

    #[test]
    fn availability_identity_distinguishes_host_port_account_and_tier() {
        let servers = [
            Server::builder("news.example", Port::try_new(119).unwrap())
                .username("reader")
                .password("first-secret")
                .tier(0)
                .build()
                .unwrap(),
            Server::builder("news.example", Port::try_new(563).unwrap())
                .username("writer")
                .password("second-secret")
                .tier(0)
                .build()
                .unwrap(),
            Server::builder("news.example", Port::try_new(119).unwrap())
                .tier(0)
                .build()
                .unwrap(),
            Server::builder("news.example", Port::try_new(119).unwrap())
                .username("reader")
                .password("first-secret")
                .tier(1)
                .build()
                .unwrap(),
        ];
        let layout = AvailabilityLayout::from_servers(&servers).unwrap();

        assert_eq!(layout.identity_count(), 4);
        for i in 0..4 {
            for j in (i + 1)..4 {
                assert_ne!(
                    layout.slot_for_backend(BackendId::from_index(i)),
                    layout.slot_for_backend(BackendId::from_index(j))
                );
            }
        }
        let different_host = [
            Server::builder("other.example", Port::try_new(119).unwrap())
                .username("reader")
                .password("third-secret")
                .build()
                .unwrap(),
        ];
        let different_layout =
            AvailabilityLayout::from_servers(&[servers[0].clone(), different_host[0].clone()])
                .unwrap();
        assert_ne!(
            different_layout.slot_for_backend(BackendId::from_index(0)),
            different_layout.slot_for_backend(BackendId::from_index(1))
        );
        assert_eq!(different_layout.identity_count(), 2);
    }

    #[test]
    fn different_hosts_do_not_share_an_availability_slot() {
        let servers = [
            Server::builder("news-a.example", Port::try_new(119).unwrap())
                .username("reader")
                .password("first-secret")
                .build()
                .unwrap(),
            Server::builder("news-b.example", Port::try_new(563).unwrap())
                .username("reader")
                .password("second-secret")
                .build()
                .unwrap(),
        ];
        let layout = AvailabilityLayout::from_servers(&servers).unwrap();

        assert_ne!(
            layout.slot_for_backend(BackendId::from_index(0)),
            layout.slot_for_backend(BackendId::from_index(1))
        );
        assert_eq!(layout.identity_count(), 2);
    }

    #[test]
    fn hybrid_registry_appends_without_reusing_slots() {
        let directory = tempfile::tempdir().unwrap();
        let first = [Server::builder("news.example", Port::try_new(119).unwrap())
            .username("reader")
            .password("secret")
            .build()
            .unwrap()];
        let first_layout =
            AvailabilityLayout::from_hybrid_registry(&first, directory.path()).unwrap();
        let first_slot = first_layout.slot_for_backend(BackendId::from_index(0));

        let expanded = [
            first[0].clone(),
            Server::builder("other.example", Port::try_new(119).unwrap())
                .build()
                .unwrap(),
        ];
        let expanded_layout =
            AvailabilityLayout::from_hybrid_registry(&expanded, directory.path()).unwrap();
        assert_eq!(
            first_slot,
            expanded_layout
                .slot_for_identity(&AvailabilityIdentity::from(&first[0]))
                .unwrap()
        );

        let reordered = [expanded[1].clone(), expanded[0].clone()];
        let reordered_layout =
            AvailabilityLayout::from_hybrid_registry(&reordered, directory.path()).unwrap();
        assert_eq!(
            first_slot,
            reordered_layout
                .slot_for_identity(&AvailabilityIdentity::from(&first[0]))
                .unwrap()
        );
        let registry = std::fs::read(directory.path().join("availability.registry")).unwrap();
        assert!(
            !registry
                .windows(b"secret".len())
                .any(|window| window == b"secret")
        );
    }

    #[test]
    fn corrupt_hybrid_registry_starts_new_epoch_without_reusing_current_slots() {
        let directory = tempfile::tempdir().unwrap();
        let servers = [Server::builder("news.example", Port::try_new(119).unwrap())
            .username("reader")
            .password("secret")
            .build()
            .unwrap()];
        let initial = AvailabilityLayout::from_hybrid_registry(&servers, directory.path()).unwrap();
        let old_epoch = initial.availability_epoch();
        std::fs::write(directory.path().join("availability.registry"), b"corrupt").unwrap();

        let recovered =
            AvailabilityLayout::from_hybrid_registry(&servers, directory.path()).unwrap();
        assert_ne!(recovered.availability_epoch(), old_epoch);
        assert_eq!(
            recovered.slot_for_backend(BackendId::from_index(0)),
            AvailabilitySlot::new(0).unwrap()
        );
    }

    #[test]
    fn same_host_distinct_ports_usernames_and_tiers_get_distinct_slots() {
        let servers = [
            Server::builder("news.example", Port::try_new(119).unwrap())
                .username("reader")
                .password("one")
                .tier(0)
                .build()
                .unwrap(),
            Server::builder("news.example", Port::try_new(563).unwrap())
                .username("reader")
                .password("one")
                .tier(0)
                .build()
                .unwrap(),
            Server::builder("news.example", Port::try_new(119).unwrap())
                .username("writer")
                .password("two")
                .tier(0)
                .build()
                .unwrap(),
            Server::builder("news.example", Port::try_new(119).unwrap())
                .tier(0)
                .build()
                .unwrap(),
            Server::builder("news.example", Port::try_new(119).unwrap())
                .username("reader")
                .password("one")
                .tier(1)
                .build()
                .unwrap(),
            // Same canonical host, port, username, and tier -> shares slot with index 0.
            Server::builder("News.Example.", Port::try_new(119).unwrap())
                .username("reader")
                .password("different-password")
                .tier(0)
                .build()
                .unwrap(),
        ];
        let layout = AvailabilityLayout::from_servers(&servers).unwrap();

        assert_eq!(layout.identity_count(), 5);
        assert_eq!(
            layout.slot_for_backend(BackendId::from_index(0)),
            layout.slot_for_backend(BackendId::from_index(5))
        );
        for i in 0..5 {
            for j in (i + 1)..5 {
                assert_ne!(
                    layout.slot_for_backend(BackendId::from_index(i)),
                    layout.slot_for_backend(BackendId::from_index(j)),
                    "backend {i} and backend {j} must not share a 430 slot"
                );
            }
        }
    }

    #[test]
    fn legacy_host_only_hybrid_registry_rotates_epoch_and_splits_distinct_configs() {
        let directory = tempfile::tempdir().unwrap();
        let legacy_epoch: u64 = 0x1234_5678_9abc_def0;
        let mut legacy = Vec::new();
        legacy.extend_from_slice(b"ANEGREG2");
        legacy.extend_from_slice(&legacy_epoch.to_le_bytes());
        legacy.extend_from_slice(&1u64.to_le_bytes());
        legacy.extend_from_slice(&(b"news.example".len() as u32).to_le_bytes());
        legacy.extend_from_slice(b"news.example");
        std::fs::write(directory.path().join("availability.registry"), legacy).unwrap();

        let servers = [
            Server::builder("news.example", Port::try_new(119).unwrap())
                .username("basic")
                .password("basic-pass")
                .tier(0)
                .build()
                .unwrap(),
            Server::builder("news.example", Port::try_new(563).unwrap())
                .username("premium")
                .password("premium-pass")
                .tier(1)
                .build()
                .unwrap(),
        ];
        let layout = AvailabilityLayout::from_hybrid_registry(&servers, directory.path()).unwrap();

        assert_ne!(layout.availability_epoch(), legacy_epoch);
        assert_eq!(layout.identity_count(), 2);
        assert_ne!(
            layout.slot_for_backend(BackendId::from_index(0)),
            layout.slot_for_backend(BackendId::from_index(1))
        );
    }

    mod prop_tests {
        use super::*;
        use proptest::prelude::*;
        use std::collections::{BTreeMap, BTreeSet};

        #[derive(Clone, Debug)]
        enum RestartOp {
            Add(u16),
            Remove(usize),
            Reorder(usize, usize),
        }

        fn server_for_host_id(id: u16) -> Server {
            Server::builder(format!("host-{id:03}.example"), Port::try_new(119).unwrap())
                .build()
                .unwrap()
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(64))]

            #[test]
            fn prop_hybrid_registry_compaction_and_epoch_isolation_across_restarts(
                initial in prop::collection::vec(0u16..256, 1..=20),
                restarts in prop::collection::vec(
                    prop::collection::vec(
                        prop_oneof![
                            3 => (0u16..256).prop_map(RestartOp::Add),
                            2 => any::<usize>().prop_map(RestartOp::Remove),
                            1 => (any::<usize>(), any::<usize>()).prop_map(|(a, b)| RestartOp::Reorder(a, b)),
                        ],
                        2..=12,
                    ),
                    24..=48,
                ),
            ) {
                let dir = tempfile::tempdir().unwrap();
                let mut active: Vec<u16> = Vec::new();
                for id in initial {
                    if !active.contains(&id) && active.len() < 64 {
                        active.push(id);
                    }
                }
                if active.is_empty() {
                    active.push(0);
                }

                let mut all_seen: BTreeSet<u16> = active.iter().copied().collect();
                let mut cumulative_in_epoch: BTreeSet<u16> = active.iter().copied().collect();
                let servers: Vec<Server> = active.iter().copied().map(server_for_host_id).collect();
                let mut layout = AvailabilityLayout::from_hybrid_registry(&servers, dir.path()).unwrap();
                let mut current_epoch = layout.availability_epoch();
                prop_assert_ne!(current_epoch, 0);

                // Track cached (DiskCachedArticle, host_id_recorded) entries across restarts.
                let mut cached_entries: Vec<(
                    crate::cache::hybrid_codec::DiskCachedArticle,
                    u16,
                )> = Vec::new();
                if let Some(&first_host) = active.first() {
                    let slot = layout.slot_for_backend(BackendId::from_index(0));
                    let mut disk_entry =
                        crate::cache::hybrid_codec::DiskCachedArticle::missing(0.into());
                    disk_entry.set_availability_epoch(current_epoch);
                    disk_entry.record_availability_missing(slot);
                    cached_entries.push((disk_entry, first_host));
                }

                let mut compactions = 0usize;
                let mut next_fresh_host = 256u16;

                for (restart_idx, ops) in restarts.into_iter().enumerate() {
                    for op in ops {
                        match op {
                            RestartOp::Add(id) => {
                                if !active.contains(&id) && active.len() < 64 {
                                    active.push(id);
                                }
                            }
                            RestartOp::Remove(idx) => {
                                if active.len() > 1 {
                                    let pos = idx % active.len();
                                    active.remove(pos);
                                }
                            }
                            RestartOp::Reorder(a, b) => {
                                if active.len() > 1 {
                                    let i = a % active.len();
                                    let j = b % active.len();
                                    active.swap(i, j);
                                }
                            }
                        }
                    }

                    // Ensure cumulative distinct hosts exceed 64 across the restart sequence.
                    if restart_idx >= 8 && all_seen.len() <= 68 {
                        let batch = (68usize.saturating_sub(all_seen.len())).clamp(1, 6);
                        for _ in 0..batch {
                            if active.len() == 64 {
                                active.remove(0);
                            }
                            active.push(next_fresh_host);
                            next_fresh_host = next_fresh_host.wrapping_add(1);
                        }
                    }
                    all_seen.extend(active.iter().copied());

                    let would_overflow = active
                        .iter()
                        .filter(|id| !cumulative_in_epoch.contains(id))
                        .count()
                        + cumulative_in_epoch.len()
                        > 64;

                    let servers: Vec<Server> =
                        active.iter().copied().map(server_for_host_id).collect();
                    let next_layout =
                        AvailabilityLayout::from_hybrid_registry(&servers, dir.path()).unwrap();
                    let next_epoch = next_layout.availability_epoch();

                    prop_assert_ne!(next_epoch, 0);
                    prop_assert!(next_layout.identity_count() <= 64);

                    // Every active host resolves to a unique slot < 64.
                    let mut seen_slots: BTreeMap<usize, u16> = BTreeMap::new();
                    for (idx, &host_id) in active.iter().enumerate() {
                        let slot = next_layout.slot_for_backend(BackendId::from_index(idx));
                        prop_assert!(slot.index() < 64);
                        if let Some(prev) = seen_slots.insert(slot.index(), host_id) {
                            prop_assert_eq!(prev, host_id, "distinct hosts collided on slot {}", slot.index());
                        }
                    }

                    if would_overflow {
                        compactions += 1;
                        prop_assert_ne!(
                            next_epoch,
                            current_epoch,
                            "compaction must choose a fresh epoch distinct from prior epoch"
                        );
                        cumulative_in_epoch = active.iter().copied().collect();
                    } else {
                        prop_assert_eq!(next_epoch, current_epoch);
                        cumulative_in_epoch.extend(active.iter().copied());
                    }

                    // Stale entries from compacted epochs must clear persisted 430 bits across restart.
                    for (stored_entry, recorded_host) in &cached_entries {
                        let entry_epoch = stored_entry.availability_epoch();
                        let mut resolved_entry = stored_entry.clone();
                        if resolved_entry.availability_epoch() != next_epoch {
                            resolved_entry.clear_availability();
                        }
                        if entry_epoch != next_epoch {
                            prop_assert_eq!(
                                resolved_entry.availability().missing_bits(),
                                0,
                                "stale entry from compacted epoch {} leaked 430 bits into epoch {}",
                                entry_epoch,
                                next_epoch
                            );
                            for (idx, _) in active.iter().enumerate() {
                                let slot = next_layout.slot_for_backend(BackendId::from_index(idx));
                                prop_assert!(resolved_entry.should_try_slot(slot));
                            }
                        } else if let Some(active_idx) = active.iter().position(|&h| h == *recorded_host) {
                            let slot = next_layout.slot_for_backend(BackendId::from_index(active_idx));
                            prop_assert!(!resolved_entry.should_try_slot(slot));
                        }
                    }

                    // Record a new cached 430 entry in the current epoch for the last active host.
                    if let Some(&last_host) = active.last() {
                        let slot = next_layout.slot_for_backend(BackendId::from_index(active.len() - 1));
                        let mut disk_entry =
                            crate::cache::hybrid_codec::DiskCachedArticle::missing(0.into());
                        disk_entry.set_availability_epoch(next_epoch);
                        disk_entry.record_availability_missing(slot);
                        cached_entries.push((disk_entry, last_host));
                    }

                    layout = next_layout;
                    current_epoch = next_epoch;
                }

                prop_assert!(all_seen.len() > 64);
                prop_assert!(compactions > 0);
                let _ = layout;
            }
        }
    }
}
