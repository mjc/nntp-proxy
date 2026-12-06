//! Stable article-availability identities, separate from transport endpoints.

use crate::config::Server;
use crate::types::{BackendId, HostName};
use anyhow::{Context, Result};
use std::fmt;
use std::fs;
use std::hash::Hasher;
use std::num::NonZeroU64;
use std::path::Path;
use twox_hash::XxHash64;

const REGISTRY_MAGIC: &[u8; 8] = b"ANEGREG2";
const MAX_REGISTRY_FIELD_BYTES: usize = 1024 * 1024;

/// A registry generation cannot use the legacy/unscoped zero value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RegistryEpoch(NonZeroU64);

impl RegistryEpoch {
    fn fresh(previous: Option<Self>) -> Self {
        loop {
            if let Some(candidate) = NonZeroU64::new(uuid::Uuid::new_v4().as_u128() as u64) {
                let epoch = Self(candidate);
                if previous != Some(epoch) {
                    return epoch;
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LayoutEpoch {
    Derived,
    Registered(RegistryEpoch),
}

/// A configured backend host whose authoritative article facts may be shared.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct AvailabilityIdentity(String);

impl From<&HostName> for AvailabilityIdentity {
    fn from(host: &HostName) -> Self {
        Self(canonicalize_host(host.as_ref()))
    }
}

impl AvailabilityIdentity {
    /// Persistence preserves the configured hostname identity without DNS
    /// resolution, applying hostname case and trailing-dot canonicalization.
    pub(crate) fn from_persisted_host(host: String) -> Result<Self> {
        let host = canonicalize_host(&host);
        if host.is_empty() || host.len() > MAX_REGISTRY_FIELD_BYTES {
            anyhow::bail!("invalid availability host length");
        }
        Ok(Self(host))
    }

    pub(crate) fn as_host(&self) -> &str {
        &self.0
    }
}

fn canonicalize_host(host: &str) -> String {
    host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase()
}

/// Bit position used by article availability state.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct AvailabilitySlot(usize);

impl AvailabilitySlot {
    #[must_use]
    pub const fn new(index: usize) -> Option<Self> {
        if index < usize::BITS as usize {
            Some(Self(index))
        } else {
            None
        }
    }

    #[must_use]
    pub(crate) const fn bit(self) -> usize {
        1usize << self.0
    }

    #[must_use]
    pub(crate) const fn index(self) -> usize {
        self.0
    }
}

/// Set of configured provider slots used for exhaustion decisions.
///
/// Slots are provider identities, not transport backend positions. A router
/// can therefore have duplicate backend entries for one slot and sparse slots
/// when identities are restored from the registry.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct AvailabilityMask(usize);

impl AvailabilityMask {
    #[must_use]
    pub const fn empty() -> Self {
        Self(0)
    }

    pub fn insert(&mut self, slot: AvailabilitySlot) {
        self.0 |= slot.bit();
    }

    #[must_use]
    pub fn from_slots(slots: &[AvailabilitySlot]) -> Self {
        let mut mask = Self::empty();
        for &slot in slots {
            mask.insert(slot);
        }
        mask
    }

    #[must_use]
    pub const fn bits(self) -> usize {
        self.0
    }
}

impl fmt::Display for AvailabilitySlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Immutable mapping from configured backend entries to provider host identities.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AvailabilityLayout {
    backend_slots: Box<[AvailabilitySlot]>,
    identities: Box<[AvailabilityIdentity]>,
    mask: AvailabilityMask,
    epoch: LayoutEpoch,
}

impl AvailabilityLayout {
    #[must_use]
    pub(crate) fn synthetic(count: usize) -> Self {
        let identities = (0..count)
            .map(|index| AvailabilityIdentity(format!("backend-{index}")))
            .collect::<Vec<_>>();
        let backend_slots = (0..count)
            .map(|index| AvailabilitySlot::new(index).expect("synthetic count fits bitmap"))
            .collect::<Vec<_>>();
        let mut mask = AvailabilityMask::empty();
        for slot in &backend_slots {
            mask.insert(*slot);
        }
        Self {
            backend_slots: backend_slots.into_boxed_slice(),
            identities: identities.into_boxed_slice(),
            mask,
            epoch: LayoutEpoch::Derived,
        }
    }

    /// Build the compact current-process layout, deduplicating configured hosts.
    pub(crate) fn from_servers(servers: &[Server]) -> Result<Self, AvailabilityLayoutError> {
        let mut identities = Vec::new();

        for server in servers {
            let identity = AvailabilityIdentity::from(&server.host);
            if !identities.contains(&identity) {
                identities.push(identity);
            }
        }
        let mut backend_slots = Vec::with_capacity(servers.len());
        for server in servers {
            let identity = AvailabilityIdentity::from(&server.host);
            let slot = identities
                .iter()
                .position(|existing| existing == &identity)
                .expect("identity was collected above");
            backend_slots.push(
                AvailabilitySlot::new(slot).ok_or(AvailabilityLayoutError::TooManyIdentities)?,
            );
        }

        let mut mask = AvailabilityMask::empty();
        for index in 0..identities.len() {
            mask.insert(AvailabilitySlot::new(index).expect("validated slot"));
        }

        Ok(Self {
            backend_slots: backend_slots.into_boxed_slice(),
            identities: identities.into_boxed_slice(),
            mask,
            epoch: LayoutEpoch::Derived,
        })
    }

    /// Load or atomically publish the hybrid registry before cache startup.
    pub(crate) fn from_hybrid_registry(servers: &[Server], cache_path: &Path) -> Result<Self> {
        fs::create_dir_all(cache_path)
            .with_context(|| format!("create hybrid cache directory {}", cache_path.display()))?;
        let mut active_identities = Vec::new();
        for server in servers {
            let identity = AvailabilityIdentity::from(&server.host);
            if !active_identities.contains(&identity) {
                active_identities.push(identity);
            }
        }
        if active_identities.len() > usize::BITS as usize {
            return Err(AvailabilityLayoutError::TooManyIdentities.into());
        }

        let path = cache_path.join("availability.registry");
        let loaded = match fs::read(&path) {
            Ok(data) => parse_registry(&data).ok(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        };

        let (identities, epoch, changed) = match loaded {
            None => (active_identities, RegistryEpoch::fresh(None), true),
            Some((mut identities, prior_epoch)) => {
                let new_count = active_identities
                    .iter()
                    .filter(|identity| !identities.contains(identity))
                    .count();
                if identities.len() + new_count <= usize::BITS as usize {
                    let mut changed = false;
                    for identity in active_identities {
                        if !identities.contains(&identity) {
                            identities.push(identity);
                            changed = true;
                        }
                    }
                    (identities, prior_epoch, changed)
                } else {
                    // Cumulative distinct hosts exceeded 64: compact to currently
                    // active identities and rotate to a fresh epoch so stale
                    // persisted 430 bits cannot alias newly assigned slots.
                    (
                        active_identities,
                        RegistryEpoch::fresh(Some(prior_epoch)),
                        true,
                    )
                }
            }
        };
        if changed {
            publish_registry(&path, epoch, &identities)?;
        }

        let mut backend_slots = Vec::with_capacity(servers.len());
        let mut configured_mask = AvailabilityMask::empty();
        for server in servers {
            let identity = AvailabilityIdentity::from(&server.host);
            let index = identities
                .iter()
                .position(|candidate| candidate == &identity)
                .expect("configured identity is in registry");
            let slot =
                AvailabilitySlot::new(index).ok_or(AvailabilityLayoutError::TooManyIdentities)?;
            configured_mask.insert(slot);
            backend_slots.push(slot);
        }
        Ok(Self {
            backend_slots: backend_slots.into_boxed_slice(),
            identities: identities.into_boxed_slice(),
            mask: configured_mask,
            epoch: LayoutEpoch::Registered(epoch),
        })
    }

    #[must_use]
    pub(crate) fn slot_for_backend(&self, backend: BackendId) -> AvailabilitySlot {
        self.backend_slots[backend.as_index()]
    }

    #[must_use]
    pub(crate) const fn identity_count(&self) -> usize {
        self.identities.len()
    }

    #[must_use]
    pub(crate) fn slot_for_identity(
        &self,
        identity: &AvailabilityIdentity,
    ) -> Option<AvailabilitySlot> {
        self.identities
            .iter()
            .position(|candidate| candidate == identity)
            .and_then(AvailabilitySlot::new)
    }

    #[must_use]
    pub(crate) fn identities(&self) -> &[AvailabilityIdentity] {
        &self.identities
    }

    #[must_use]
    pub(crate) fn fingerprint(&self) -> u64 {
        let mut hasher = XxHash64::default();
        let mut identities = self.identities.to_vec();
        identities.sort_unstable();
        for identity in &identities {
            hasher.write(identity.as_host().as_bytes());
            hasher.write_u8(0);
        }
        hasher.finish().max(1)
    }

    #[must_use]
    pub(crate) fn availability_epoch(&self) -> u64 {
        match self.epoch {
            LayoutEpoch::Derived => self.fingerprint(),
            LayoutEpoch::Registered(epoch) => epoch.0.get(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AvailabilityLayoutError {
    TooManyIdentities,
}

impl fmt::Display for AvailabilityLayoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooManyIdentities => write!(f, "too many availability identities"),
        }
    }
}

impl std::error::Error for AvailabilityLayoutError {}

fn parse_registry(data: &[u8]) -> Result<(Vec<AvailabilityIdentity>, RegistryEpoch)> {
    if data.len() < REGISTRY_MAGIC.len() + 2 * size_of::<u64>()
        || &data[..REGISTRY_MAGIC.len()] != REGISTRY_MAGIC
    {
        anyhow::bail!("invalid hybrid availability registry");
    }
    let mut cursor = REGISTRY_MAGIC.len();
    let epoch = RegistryEpoch(
        NonZeroU64::new(read_u64(data, &mut cursor)?)
            .context("invalid hybrid availability registry epoch")?,
    );
    let count = usize::try_from(read_u64(data, &mut cursor)?)?;
    if count > usize::BITS as usize {
        anyhow::bail!("hybrid availability registry has too many identities");
    }
    let mut identities = Vec::with_capacity(count);
    for _ in 0..count {
        let host = read_string(data, &mut cursor, "host")?;
        let identity = AvailabilityIdentity::from_persisted_host(host)?;
        if identities.contains(&identity) {
            anyhow::bail!("duplicate hybrid availability identity");
        }
        identities.push(identity);
    }
    if cursor != data.len() {
        anyhow::bail!("trailing hybrid availability registry bytes");
    }
    Ok((identities, epoch))
}

fn publish_registry(
    path: &Path,
    epoch: RegistryEpoch,
    identities: &[AvailabilityIdentity],
) -> Result<()> {
    let mut data = Vec::new();
    data.extend_from_slice(REGISTRY_MAGIC);
    data.extend_from_slice(&epoch.0.get().to_le_bytes());
    data.extend_from_slice(&(identities.len() as u64).to_le_bytes());
    for identity in identities {
        write_string(&mut data, identity.as_host())?;
    }
    let temporary = path.with_extension("registry.tmp");
    fs::write(&temporary, data).with_context(|| format!("write {}", temporary.display()))?;
    if let Err(error) = crate::io_util::atomic_replace_file(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(error).with_context(|| format!("publish {}", path.display()));
    }
    Ok(())
}

fn write_string(data: &mut Vec<u8>, value: &str) -> Result<()> {
    let bytes = value.as_bytes();
    if bytes.len() > MAX_REGISTRY_FIELD_BYTES {
        anyhow::bail!("hybrid availability identity field is too long");
    }
    data.extend_from_slice(&(u32::try_from(bytes.len())?).to_le_bytes());
    data.extend_from_slice(bytes);
    Ok(())
}

fn read_string(data: &[u8], cursor: &mut usize, field: &str) -> Result<String> {
    let length = usize::try_from(read_u32(data, cursor)?)?;
    if length == 0 || length > MAX_REGISTRY_FIELD_BYTES {
        anyhow::bail!("invalid hybrid availability {field} length");
    }
    let end = cursor
        .checked_add(length)
        .context("identity length overflow")?;
    let bytes = data
        .get(*cursor..end)
        .ok_or_else(|| anyhow::anyhow!("truncated hybrid availability {field}"))?;
    *cursor = end;
    Ok(String::from_utf8(bytes.to_vec())?)
}

fn read_u32(data: &[u8], cursor: &mut usize) -> Result<u32> {
    let bytes = data
        .get(*cursor..cursor.saturating_add(size_of::<u32>()))
        .ok_or_else(|| anyhow::anyhow!("truncated hybrid availability u32"))?;
    *cursor += size_of::<u32>();
    Ok(u32::from_le_bytes(bytes.try_into()?))
}

fn read_u64(data: &[u8], cursor: &mut usize) -> Result<u64> {
    let bytes = data
        .get(*cursor..cursor.saturating_add(size_of::<u64>()))
        .ok_or_else(|| anyhow::anyhow!("truncated hybrid availability u64"))?;
    *cursor += size_of::<u64>();
    Ok(u64::from_le_bytes(bytes.try_into()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Port;
    use proptest::prelude::*;
    use std::collections::HashSet;

    fn make_server(host: &str, port: u16, idx: usize) -> Server {
        Server::builder(host, Port::try_new(port).unwrap())
            .name(format!("srv-{idx}"))
            .build()
            .unwrap()
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn prop_availability_layout_deduplicates_hosts_and_fingerprint_is_permutation_invariant(
            specs in proptest::collection::vec(
                (
                    0usize..6usize,
                    any::<bool>(),
                    any::<bool>(),
                    prop_oneof![Just(119u16), Just(563u16), Just(443u16)],
                ),
                1..=16,
            ),
        ) {
            const BASE_HOSTS: [&str; 6] = [
                "news.alpha.example",
                "news.beta.example",
                "news.gamma.example",
                "news.delta.example",
                "news.epsilon.example",
                "192.0.2.10",
            ];

            let servers: Vec<Server> = specs
                .iter()
                .enumerate()
                .map(|(idx, &(host_idx, uppercase, trailing_dot, port))| {
                    let mut host = BASE_HOSTS[host_idx].to_string();
                    if uppercase {
                        host = host.to_ascii_uppercase();
                    }
                    if trailing_dot {
                        host.push('.');
                    }
                    make_server(&host, port, idx)
                })
                .collect();

            let layout = AvailabilityLayout::from_servers(&servers).expect("layout fits 64 slots");
            let expected_unique: HashSet<String> = specs
                .iter()
                .map(|&(host_idx, ..)| BASE_HOSTS[host_idx].to_string())
                .collect();
            prop_assert_eq!(layout.identity_count(), expected_unique.len());
            prop_assert!(layout.fingerprint() >= 1);

            // Case/trailing-dot/port variants of the same canonical host must share one slot.
            for (i, &(host_i, ..)) in specs.iter().enumerate() {
                let slot_i = layout.slot_for_backend(BackendId::from_index(i));
                for (j, &(host_j, ..)) in specs.iter().enumerate() {
                    let slot_j = layout.slot_for_backend(BackendId::from_index(j));
                    prop_assert_eq!(host_i == host_j, slot_i == slot_j);
                }
            }

            // Reversing/permuting the server list must yield the exact same fingerprint.
            let mut reversed = servers.clone();
            reversed.reverse();
            let reversed_layout =
                AvailabilityLayout::from_servers(&reversed).expect("reversed layout fits");
            prop_assert_eq!(layout.fingerprint(), reversed_layout.fingerprint());

            // Persisting to hybrid registry and reloading in reversed order preserves
            // every registered slot assignment and keeps the same epoch.
            let dir = tempfile::tempdir().expect("tempdir");
            let reg1 = AvailabilityLayout::from_hybrid_registry(&servers, dir.path())
                .expect("first registry publish");
            let reg2 = AvailabilityLayout::from_hybrid_registry(&reversed, dir.path())
                .expect("second registry load");
            prop_assert_eq!(reg1.availability_epoch(), reg2.availability_epoch());
            prop_assert_eq!(reg1.identities(), reg2.identities());
            for (i, server) in servers.iter().enumerate() {
                let identity = AvailabilityIdentity::from(&server.host);
                prop_assert_eq!(
                    reg1.slot_for_identity(&identity),
                    reg2.slot_for_identity(&identity)
                );
                prop_assert_eq!(
                    reg1.slot_for_backend(BackendId::from_index(i)),
                    reg2.slot_for_identity(&identity).unwrap()
                );
            }
        }

        #[test]
        fn prop_hybrid_registry_compacts_and_rotates_epoch_above_slot_limit(
            first_count in 33usize..=64usize,
            second_count in 33usize..=64usize,
        ) {
            prop_assume!(first_count + second_count > usize::BITS as usize);
            let dir = tempfile::tempdir().expect("tempdir");

            let batch1: Vec<Server> = (0..first_count)
                .map(|i| make_server(&format!("batch1-h{i}.example"), 119, i))
                .collect();
            let batch2: Vec<Server> = (0..second_count)
                .map(|i| make_server(&format!("batch2-h{i}.example"), 119, i))
                .collect();

            let reg1 = AvailabilityLayout::from_hybrid_registry(&batch1, dir.path())
                .expect("batch1 fits");
            let reg2 = AvailabilityLayout::from_hybrid_registry(&batch2, dir.path())
                .expect("batch2 compacts cleanly");

            prop_assert_eq!(reg2.identity_count(), second_count);
            prop_assert_ne!(
                reg1.availability_epoch(),
                reg2.availability_epoch(),
                "compacting past 64 cumulative identities must rotate availability epoch"
            );
            prop_assert_ne!(reg2.availability_epoch(), 0);
        }
    }
}
