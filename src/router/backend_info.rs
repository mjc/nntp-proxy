//! Backend connection information and load tracking types
//!
//! Contains `BackendInfo` (the per-backend metadata) and its supporting
//! atomic counter types for load balancing.

use derive_more::{AsRef, Deref, Display, From};
use std::cmp::Ordering as CmpOrdering;
use std::num::{NonZeroU64, NonZeroUsize};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use crate::cache::AvailabilitySlot;
use crate::pool::DeadpoolConnectionProvider;
use crate::router::backend_queue::BackendQueue;
use crate::types::{BackendId, ServerName};

/// Load ratio (pending requests / max connections)
///
/// Lower ratios indicate less loaded backends. Range: 0.0 (empty) to `f64::MAX` (no capacity).
#[derive(Debug, Clone, Copy, PartialEq, Display, From, AsRef, Deref)]
pub struct LoadRatio(f64);

impl LoadRatio {
    /// Maximum load ratio when no capacity available
    pub const MAX: Self = Self(f64::MAX);

    /// Minimum load ratio for empty backend
    pub const MIN: Self = Self(0.0);

    /// Create a new load ratio
    #[inline]
    #[must_use]
    pub const fn new(ratio: f64) -> Self {
        Self(ratio)
    }

    /// Create a load ratio from integer `(active, max_size)` counts.
    ///
    /// Keeps connection capacity as an integer for the zero-capacity guard and
    /// converts to `f64` only for the final display/ranking ratio.
    #[inline]
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn from_counts(active: usize, max_size: usize) -> Self {
        if max_size > 0 {
            Self(active as f64 / max_size as f64)
        } else {
            Self::MAX
        }
    }

    /// Get the inner f64 value
    #[inline]
    #[must_use]
    pub const fn get(&self) -> f64 {
        self.0
    }
}

impl PartialOrd for LoadRatio {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        self.0.partial_cmp(&other.0)
    }
}

/// Exact rational load score (`active / capacity`) for integer least-loaded routing.
///
/// Compares candidates via exact `u128` cross-multiplication so routing avoids
/// floating-point conversion, division, and `NaN`/rounding edge cases.
#[derive(Debug, Clone, Copy)]
pub(super) struct ExactLoadRatio {
    saturated: bool,
    active: usize,
    capacity: NonZeroUsize,
}

impl ExactLoadRatio {
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(super) const fn new(active: usize, capacity: NonZeroUsize) -> Self {
        Self::with_saturation(active >= capacity.get(), active, capacity)
    }

    #[inline]
    #[must_use]
    pub(super) const fn with_saturation(
        saturated: bool,
        active: usize,
        capacity: NonZeroUsize,
    ) -> Self {
        Self {
            saturated,
            active,
            capacity,
        }
    }
}

impl PartialEq for ExactLoadRatio {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == CmpOrdering::Equal
    }
}

impl Eq for ExactLoadRatio {}

impl PartialOrd for ExactLoadRatio {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for ExactLoadRatio {
    #[inline]
    fn cmp(&self, other: &Self) -> CmpOrdering {
        self.saturated.cmp(&other.saturated).then_with(|| {
            let lhs = (self.active as u128) * (other.capacity.get() as u128);
            let rhs = (other.active as u128) * (self.capacity.get() as u128);
            lhs.cmp(&rhs)
        })
    }
}

#[inline]
const fn mul_u128_wide(a: u128, b: u128) -> (u128, u128) {
    let lo_mask = u64::MAX as u128;
    let a_lo = a & lo_mask;
    let a_hi = a >> 64;
    let b_lo = b & lo_mask;
    let b_hi = b >> 64;

    let lo_lo = a_lo * b_lo;
    let lo_hi = a_lo * b_hi;
    let hi_lo = a_hi * b_lo;
    let hi_hi = a_hi * b_hi;

    let mid = (lo_lo >> 64) + (lo_hi & lo_mask) + (hi_lo & lo_mask);
    let lo = (lo_lo & lo_mask) | ((mid & lo_mask) << 64);
    let hi = hi_hi + (lo_hi >> 64) + (hi_lo >> 64) + (mid >> 64);
    (hi, lo)
}

/// Service-time-weighted load score for integer least-loaded routing.
///
/// Ranks unsaturated backends (`active < capacity`) strictly ahead of saturated
/// ones so requests never queue behind a full pool while another eligible backend
/// in the same tier still has a free slot. Within each group, compares exact
/// expected service work `((active + 1) * service_us) / capacity` via exact
/// overflow-free cross-multiplication.
#[derive(Debug, Clone, Copy)]
pub(super) struct ServiceWeightedLoadScore {
    saturated: bool,
    weighted_numerator: u128,
    capacity: NonZeroUsize,
}

impl ServiceWeightedLoadScore {
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(super) const fn new(active: usize, capacity: NonZeroUsize, service_us: NonZeroU64) -> Self {
        Self::with_saturation(active >= capacity.get(), active, capacity, service_us)
    }

    #[inline]
    #[must_use]
    pub(super) const fn with_saturation(
        saturated: bool,
        active: usize,
        capacity: NonZeroUsize,
        service_us: NonZeroU64,
    ) -> Self {
        let weighted_numerator = ((active as u128) + 1) * (service_us.get() as u128);
        Self {
            saturated,
            weighted_numerator,
            capacity,
        }
    }
}

impl PartialEq for ServiceWeightedLoadScore {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == CmpOrdering::Equal
    }
}

impl Eq for ServiceWeightedLoadScore {}

impl PartialOrd for ServiceWeightedLoadScore {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for ServiceWeightedLoadScore {
    #[inline]
    fn cmp(&self, other: &Self) -> CmpOrdering {
        self.saturated.cmp(&other.saturated).then_with(|| {
            let lhs = mul_u128_wide(self.weighted_numerator, other.capacity.get() as u128);
            let rhs = mul_u128_wide(other.weighted_numerator, self.capacity.get() as u128);
            lhs.cmp(&rhs)
        })
    }
}

/// Lock-free EWMA of successful article/body delivery duration in microseconds.
///
/// Starts at `0` (unmeasured) so backends are probed using unweighted load ratios
/// until every eligible backend in the tier has at least one observation. Clamped
/// to a 1 ms floor so sub-millisecond loopback jitter does not skew equal pools.
#[derive(Debug, Clone)]
pub(super) struct ServiceTimeEwma(Arc<AtomicU64>);

impl ServiceTimeEwma {
    const MIN_SERVICE_US: u64 = 1_000;
    const MAX_SERVICE_US: u64 = 60_000_000;

    #[must_use]
    pub(super) fn new() -> Self {
        Self(Arc::new(AtomicU64::new(0)))
    }

    #[inline]
    #[must_use]
    pub(super) fn get(&self) -> Option<NonZeroU64> {
        NonZeroU64::new(self.0.load(Ordering::Relaxed))
    }

    #[inline]
    pub(super) fn record(&self, duration: Duration) {
        let sample = u64::try_from(duration.as_micros())
            .unwrap_or(Self::MAX_SERVICE_US)
            .clamp(Self::MIN_SERVICE_US, Self::MAX_SERVICE_US);
        let prev = self.0.load(Ordering::Relaxed);
        let next = if prev == 0 {
            sample
        } else {
            // Alpha = 1/8 reacts quickly to both stalls and recoveries.
            prev.saturating_sub(prev >> 3).saturating_add(sample >> 3)
        };
        let clamped = next.clamp(Self::MIN_SERVICE_US, Self::MAX_SERVICE_US);
        if clamped != prev {
            self.0.store(clamped, Ordering::Relaxed);
        }
    }
}

/// Atomic counter for pending requests on a backend
#[derive(Debug, Clone, Display, From, AsRef, Deref)]
#[display("PendingCount({})", "_0.load(Ordering::Relaxed)")]
pub struct PendingCount(Arc<AtomicUsize>);

// Manual PartialEq because Arc<AtomicUsize> doesn't auto-derive
impl PartialEq for PendingCount {
    fn eq(&self, other: &Self) -> bool {
        self.get() == other.get()
    }
}

impl PartialEq<usize> for PendingCount {
    fn eq(&self, other: &usize) -> bool {
        self.get() == *other
    }
}

impl Eq for PendingCount {}

impl PendingCount {
    /// Create a new pending count initialized to zero
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self(Arc::new(AtomicUsize::new(0)))
    }

    /// Increment the pending count
    #[inline]
    pub fn increment(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }

    /// Increment the pending count only if it still matches the observed value.
    #[inline]
    #[must_use]
    pub fn try_increment_from(&self, observed: usize) -> bool {
        self.0
            .compare_exchange(observed, observed + 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Decrement the pending count
    #[inline]
    pub fn decrement(&self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }

    /// Get the current pending count
    #[inline]
    #[must_use]
    pub fn get(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }
}

impl Default for PendingCount {
    fn default() -> Self {
        Self::new()
    }
}

/// Atomic counter for stateful connections on a backend
#[derive(Debug, Clone, Display, From, AsRef, Deref)]
#[display("StatefulCount({})", "_0.load(Ordering::Relaxed)")]
pub struct StatefulCount(Arc<AtomicUsize>);

// Manual PartialEq because Arc<AtomicUsize> doesn't auto-derive
impl PartialEq for StatefulCount {
    fn eq(&self, other: &Self) -> bool {
        self.get() == other.get()
    }
}

impl PartialEq<usize> for StatefulCount {
    fn eq(&self, other: &usize) -> bool {
        self.get() == *other
    }
}

impl Eq for StatefulCount {}

impl StatefulCount {
    /// Create a new stateful count initialized to zero
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self(Arc::new(AtomicUsize::new(0)))
    }

    /// Get the current stateful count
    #[inline]
    #[must_use]
    pub fn get(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }

    /// Try to acquire a stateful slot (compare-exchange loop)
    ///
    /// Returns true if successfully incremented below `max_stateful` limit
    #[must_use]
    pub fn try_acquire(&self, max_stateful: usize) -> bool {
        let mut current = self.0.load(Ordering::Acquire);
        loop {
            if current >= max_stateful {
                return false;
            }

            match self.0.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    /// Release a stateful slot (decrement if > 0)
    ///
    /// Returns `Ok(previous_value)` if successfully decremented, `Err(0)` if already zero
    ///
    /// # Errors
    /// Returns `Err(0)` when the counter is already zero and cannot be decremented.
    pub fn release(&self) -> Result<usize, usize> {
        self.0
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                if current == 0 {
                    None
                } else {
                    Some(current - 1)
                }
            })
    }
}

impl Default for StatefulCount {
    fn default() -> Self {
        Self::new()
    }
}

/// Backend connection information
#[derive(Debug, Clone)]
pub struct BackendInfo {
    /// Backend identifier
    pub(super) id: BackendId,
    /// Article-availability identity slot, shared by equivalent transports.
    pub(super) availability_slot: AvailabilitySlot,
    /// Server name for logging
    pub(super) name: ServerName,
    /// Connection provider for this backend
    pub(super) provider: DeadpoolConnectionProvider,
    /// Number of pending requests on this backend (for load balancing)
    pub(super) pending_count: PendingCount,
    /// Number of connections in stateful mode (for hybrid routing reservation)
    pub(super) stateful_count: StatefulCount,
    /// Server tier for prioritization (lower = higher priority)
    pub(super) tier: u8,
    /// Optional lock-free request queue for cross-client backend pipelining.
    pub(super) pipeline_queue: Option<Arc<BackendQueue>>,
    /// EWMA of successful article/body delivery duration for least-loaded routing.
    pub(super) service_time: ServiceTimeEwma,
}

impl BackendInfo {
    /// Return `(active_load, max_connections)` counts used for load ratio scoring.
    #[must_use]
    pub(super) fn load_counts(&self) -> (usize, usize) {
        let status = self.provider.status_counts();
        let checked_out = status.size.saturating_sub(status.available);
        let active = self
            .pending_count
            .get()
            .max(checked_out.saturating_add(status.waiting));
        (active, status.max_size)
    }

    /// Calculate load ratio (pending requests / max connections)
    ///
    /// Lower ratios indicate less loaded backends.
    #[must_use]
    pub(super) fn load_ratio(&self) -> LoadRatio {
        let (active, max_size) = self.load_counts();
        LoadRatio::from_counts(active, max_size)
    }
}

#[cfg(test)]
mod tests {
    use super::{ExactLoadRatio, LoadRatio};
    use std::cmp::Ordering;
    use std::num::NonZeroUsize;

    #[test]
    fn exact_load_ratio_orders_and_ties_without_floats() {
        let half_a = ExactLoadRatio::new(3, NonZeroUsize::new(6).unwrap());
        let half_b = ExactLoadRatio::new(4, NonZeroUsize::new(8).unwrap());
        let third = ExactLoadRatio::new(1, NonZeroUsize::new(3).unwrap());
        let two_fifths = ExactLoadRatio::new(2, NonZeroUsize::new(5).unwrap());

        assert_eq!(half_a.cmp(&half_b), Ordering::Equal);
        assert_eq!(half_a, half_b);
        assert!(third < two_fifths);
        assert!(two_fifths < half_a);

        // Large values do not overflow u128 cross-multiplication.
        let max_a = ExactLoadRatio::new(usize::MAX, NonZeroUsize::new(usize::MAX).unwrap());
        let one = ExactLoadRatio::new(1, NonZeroUsize::new(1).unwrap());
        assert_eq!(max_a, one);
    }

    #[test]
    fn load_ratio_from_counts_handles_zero_capacity() {
        assert_eq!(LoadRatio::from_counts(0, 0), LoadRatio::MAX);
        assert_eq!(LoadRatio::from_counts(5, 0), LoadRatio::MAX);
        assert!((LoadRatio::from_counts(3, 8).get() - 0.375).abs() < 1e-12);
    }

    #[test]
    fn service_weighted_load_score_prefers_unsaturated_and_faster_backends() {
        use super::{ServiceTimeEwma, ServiceWeightedLoadScore};
        use std::num::NonZeroU64;
        use std::time::Duration;

        let cap_fast = NonZeroUsize::new(40).unwrap();
        let cap_slow = NonZeroUsize::new(50).unwrap();
        let fast_us = NonZeroU64::new(300_000).unwrap();
        let slow_us = NonZeroU64::new(1_500_000).unwrap();

        // Both unsaturated: faster backend wins even with higher occupancy until its
        // expected work catches up.
        let fast_half = ServiceWeightedLoadScore::new(20, cap_fast, fast_us);
        let slow_low = ServiceWeightedLoadScore::new(6, cap_slow, slow_us);
        assert!(fast_half < slow_low);

        // Once the fast backend reaches capacity, any unsaturated slower backend must
        // win so requests use free slots instead of queueing behind a full pool.
        let fast_full = ServiceWeightedLoadScore::new(40, cap_fast, fast_us);
        let slow_almost_full = ServiceWeightedLoadScore::new(49, cap_slow, slow_us);
        assert!(slow_almost_full < fast_full);

        // EWMA clamps sub-millisecond loopback timings to 1ms so local pools tie cleanly.
        let ewma = ServiceTimeEwma::new();
        assert_eq!(ewma.get(), None);
        ewma.record(Duration::from_micros(120));
        assert_eq!(ewma.get(), NonZeroU64::new(1_000));
        ewma.record(Duration::from_millis(800));
        let updated = ewma.get().unwrap().get();
        assert!(updated > 90_000 && updated < 120_000);
    }

    mod prop_tests {
        use super::super::{
            ExactLoadRatio, ServiceTimeEwma, ServiceWeightedLoadScore, mul_u128_wide,
        };
        use proptest::prelude::*;
        use std::cmp::Ordering;
        use std::num::{NonZeroU64, NonZeroUsize};
        use std::time::Duration;

        #[test]
        fn mul_u128_wide_matches_small_products_and_high_carry_boundaries() {
            assert_eq!(mul_u128_wide(0, u128::MAX), (0, 0));
            assert_eq!(mul_u128_wide(u128::MAX, u128::MAX), (u128::MAX - 1, 1));
            assert_eq!(mul_u128_wide(1u128 << 127, 1u128 << 127), (1u128 << 126, 0));
            assert_eq!(
                mul_u128_wide((1u128 << 64) - 1, (1u128 << 64) - 1),
                (0, ((1u128 << 64) - 1) * ((1u128 << 64) - 1))
            );
        }

        fn extreme_usize() -> impl Strategy<Value = usize> {
            prop_oneof![0usize..=64, (usize::MAX - 32)..=usize::MAX, any::<usize>(),]
        }

        fn extreme_nonzero_usize() -> impl Strategy<Value = NonZeroUsize> {
            prop_oneof![
                1usize..=64,
                (usize::MAX - 32)..=usize::MAX,
                1usize..=usize::MAX,
            ]
            .prop_map(|v| NonZeroUsize::new(v).unwrap())
        }

        fn extreme_nonzero_u64() -> impl Strategy<Value = NonZeroU64> {
            prop_oneof![
                1u64..=10_000,
                1_000u64..=60_000_000,
                (u64::MAX - 32)..=u64::MAX,
                1u64..=u64::MAX,
            ]
            .prop_map(|v| NonZeroU64::new(v).unwrap())
        }

        proptest! {
            #[test]
            fn prop_service_weighted_load_score_prefers_free_slots_and_never_overflows(
                cap_free in extreme_nonzero_usize(),
                free_active_frac in 0.0f64..1.0f64,
                cap_sat in extreme_nonzero_usize(),
                sat_extra in 0usize..=100,
                service_free in extreme_nonzero_u64(),
                service_sat in extreme_nonzero_u64(),
            ) {
                // Guarantee active_free < cap_free (at least one free slot).
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::cast_precision_loss)]
                let active_free = ((cap_free.get() - 1) as f64 * free_active_frac) as usize;
                let active_free = active_free.min(cap_free.get() - 1);
                let active_sat = cap_sat.get().saturating_add(sat_extra);

                let free_score = ServiceWeightedLoadScore::new(active_free, cap_free, service_free);
                let sat_score = ServiceWeightedLoadScore::new(active_sat, cap_sat, service_sat);

                prop_assert_eq!(free_score.cmp(&sat_score), Ordering::Less);
                prop_assert_eq!(sat_score.cmp(&free_score), Ordering::Greater);
                prop_assert_eq!(free_score.cmp(&free_score), Ordering::Equal);
                prop_assert_eq!(sat_score.cmp(&sat_score), Ordering::Equal);
            }

            #[test]
            fn prop_service_weighted_load_score_total_order_overflow_free(
                a_active in extreme_usize(),
                a_cap in extreme_nonzero_usize(),
                a_svc in extreme_nonzero_u64(),
                b_active in extreme_usize(),
                b_cap in extreme_nonzero_usize(),
                b_svc in extreme_nonzero_u64(),
                c_active in extreme_usize(),
                c_cap in extreme_nonzero_usize(),
                c_svc in extreme_nonzero_u64(),
            ) {
                let a = ServiceWeightedLoadScore::new(a_active, a_cap, a_svc);
                let b = ServiceWeightedLoadScore::new(b_active, b_cap, b_svc);
                let c = ServiceWeightedLoadScore::new(c_active, c_cap, c_svc);

                prop_assert_eq!(a.cmp(&b), b.cmp(&a).reverse());
                prop_assert_eq!(b.cmp(&c), c.cmp(&b).reverse());
                prop_assert_eq!(a.cmp(&c), c.cmp(&a).reverse());

                if a <= b && b <= c {
                    prop_assert!(a <= c);
                }
                if a >= b && b >= c {
                    prop_assert!(a >= c);
                }

                // Exact mathematical monotonicity within the same saturation tier, including
                // combinations whose product ((active + 1) * service_us * cap) overflows u128.
                let base = ServiceWeightedLoadScore::new(a_active, a_cap, a_svc);
                if a_active < usize::MAX {
                    let more_active = ServiceWeightedLoadScore::new(a_active + 1, a_cap, a_svc);
                    if (a_active < a_cap.get()) == (a_active + 1 < a_cap.get()) {
                        prop_assert!(base < more_active);
                    }
                }
                if let Some(higher_svc) = a_svc.get().checked_add(1).and_then(NonZeroU64::new) {
                    let slower = ServiceWeightedLoadScore::new(a_active, a_cap, higher_svc);
                    prop_assert!(base < slower);
                }
                if let (Some(double_svc), Some(double_cap)) = (
                    a_svc.get().checked_mul(2).and_then(NonZeroU64::new),
                    a_cap.get().checked_mul(2).and_then(NonZeroUsize::new),
                ) {
                    let active_sat = a_active >= a_cap.get();
                    if (a_active >= double_cap.get()) == active_sat {
                        let scaled =
                            ServiceWeightedLoadScore::new(a_active, double_cap, double_svc);
                        prop_assert_eq!(base.cmp(&scaled), Ordering::Equal);
                    }
                }
            }

            #[test]
            fn prop_exact_load_ratio_overflow_free_and_free_slots_beat_saturated(
                cap_free in extreme_nonzero_usize(),
                free_active_frac in 0.0f64..1.0f64,
                cap_sat in extreme_nonzero_usize(),
                sat_extra in 0usize..=100,
            ) {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, clippy::cast_precision_loss)]
                let active_free = ((cap_free.get() - 1) as f64 * free_active_frac) as usize;
                let active_free = active_free.min(cap_free.get() - 1);
                let active_sat = cap_sat.get().saturating_add(sat_extra);

                let free_ratio = ExactLoadRatio::new(active_free, cap_free);
                let sat_ratio = ExactLoadRatio::new(active_sat, cap_sat);

                prop_assert!(free_ratio < sat_ratio);
                prop_assert_eq!(free_ratio.cmp(&free_ratio), Ordering::Equal);
                prop_assert_eq!(sat_ratio.cmp(&sat_ratio), Ordering::Equal);
            }

            #[test]
            fn prop_service_time_ewma_stays_bounded(
                durations_ns in prop::collection::vec(
                    prop_oneof![
                        0u64..=10_000_000,
                        1_000_000u64..=120_000_000_000,
                        Just(u64::MAX),
                    ],
                    1..=32,
                )
            ) {
                let ewma = ServiceTimeEwma::new();
                prop_assert_eq!(ewma.get(), None);

                for ns in durations_ns {
                    let duration = if ns == u64::MAX {
                        Duration::MAX
                    } else {
                        Duration::from_nanos(ns)
                    };
                    ewma.record(duration);
                    let value = ewma.get().expect("EWMA must be Some after any record");
                    prop_assert!(value.get() >= 1_000 && value.get() <= 60_000_000);
                }
            }
        }
    }

    proptest::proptest! {
        #[test]
        fn pending_count_returns_to_zero_across_concurrent_cas_and_cancellations(
            ops in proptest::collection::vec((proptest::bool::ANY, proptest::bool::ANY), 1..64),
        ) {
            struct Guard(super::PendingCount);
            impl Drop for Guard {
                fn drop(&mut self) {
                    self.0.decrement();
                }
            }

            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let pending = super::PendingCount::new();
                let mut handles = Vec::with_capacity(ops.len());
                for (use_cas, cancel_after_acquire) in ops {
                    let p = pending.clone();
                    let handle = tokio::spawn(async move {
                        if use_cas {
                            loop {
                                let observed = p.get();
                                if p.try_increment_from(observed) {
                                    break;
                                }
                                tokio::task::yield_now().await;
                            }
                        } else {
                            p.increment();
                        }
                        let _guard = Guard(p);
                        if cancel_after_acquire {
                            std::future::pending::<()>().await;
                        } else {
                            tokio::task::yield_now().await;
                        }
                    });
                    handles.push((cancel_after_acquire, handle));
                }

                // Drive spawned tasks so some reach mid-flight before cancellation.
                tokio::task::yield_now().await;
                tokio::task::yield_now().await;

                for (cancel_after_acquire, handle) in handles {
                    if cancel_after_acquire {
                        handle.abort();
                    }
                    let _ = handle.await;
                }

                assert_eq!(pending.get(), 0);
            });
        }
    }
}
