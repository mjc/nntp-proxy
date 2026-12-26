//! Stable article-availability identities, separate from transport endpoints.

use crate::config::Server;
use crate::types::BackendId;
use anyhow::{Context, Result};
use std::fmt;
use std::fs;
use std::hash::Hasher;
use std::num::NonZeroU64;
use std::path::Path;
use twox_hash::XxHash64;

const REGISTRY_MAGIC: &[u8; 8] = b"ANEGREG3";
const LEGACY_REGISTRY_MAGIC_V2: &[u8; 8] = b"ANEGREG2";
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

/// A configured backend identity whose authoritative article facts may be shared.
///
/// Distinct ports, usernames/accounts, or tiers on the same hostname can have
/// different retention or entitlements, so they never share negative `430`
/// suppression slots.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct AvailabilityIdentity {
    host: String,
    port: u16,
    username: Option<String>,
    tier: u8,
}

impl From<&Server> for AvailabilityIdentity {
    fn from(server: &Server) -> Self {
        Self {
            host: canonicalize_host(server.host.as_ref()),
            port: server.port.get(),
            username: server.username.clone(),
            tier: server.tier,
        }
    }
}

impl AvailabilityIdentity {
    /// Persistence preserves the configured hostname identity without DNS
    /// resolution, applying hostname case and trailing-dot canonicalization,
    /// together with port, optional username (never password), and tier.
    pub(crate) fn from_persisted(
        host: String,
        port: u16,
        username: Option<String>,
        tier: u8,
    ) -> Result<Self> {
        let host = canonicalize_host(&host);
        if host.is_empty() || host.len() > MAX_REGISTRY_FIELD_BYTES {
            anyhow::bail!("invalid availability host length");
        }
        if let Some(ref user) = username
            && user.len() > MAX_REGISTRY_FIELD_BYTES
        {
            anyhow::bail!("invalid availability username length");
        }
        Ok(Self {
            host,
            port,
            username,
            tier,
        })
    }

    pub(crate) fn write_persisted(&self, data: &mut Vec<u8>) -> Result<()> {
        write_string(data, &self.host)?;
        data.extend_from_slice(&self.port.to_le_bytes());
        match &self.username {
            None => data.push(0),
            Some(username) => {
                data.push(1);
                write_optional_string(data, username)?;
            }
        }
        data.push(self.tier);
        Ok(())
    }

    pub(crate) fn read_persisted(data: &[u8], cursor: &mut usize) -> Result<Self> {
        let host = read_string(data, cursor, "host")?;
        let port = read_u16(data, cursor)?;
        let username = match read_u8(data, cursor)? {
            0 => None,
            1 => Some(read_optional_string(data, cursor, "username")?),
            other => anyhow::bail!("invalid hybrid availability username tag: {other}"),
        };
        let tier = read_u8(data, cursor)?;
        Self::from_persisted(host, port, username, tier)
    }

    pub(crate) fn hash_into(&self, hasher: &mut XxHash64) {
        hasher.write_u64(self.host.len() as u64);
        hasher.write(self.host.as_bytes());
        hasher.write_u8(0);
        hasher.write_u16(self.port);
        match &self.username {
            None => hasher.write_u8(0),
            Some(username) => {
                hasher.write_u8(1);
                hasher.write_u64(username.len() as u64);
                hasher.write(username.as_bytes());
            }
        }
        hasher.write_u8(self.tier);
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
            .map(|index| AvailabilityIdentity {
                host: format!("backend-{index}"),
                port: 0,
                username: None,
                tier: 0,
            })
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

    /// Build the compact current-process layout, deduplicating identical backend identities.
    pub(crate) fn from_servers(servers: &[Server]) -> Result<Self, AvailabilityLayoutError> {
        let mut identities = Vec::new();

        for server in servers {
            let identity = AvailabilityIdentity::from(server);
            if !identities.contains(&identity) {
                identities.push(identity);
            }
        }
        let mut backend_slots = Vec::with_capacity(servers.len());
        for server in servers {
            let identity = AvailabilityIdentity::from(server);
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
            let identity = AvailabilityIdentity::from(server);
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
            Some(LoadedRegistry::Legacy { prior_epoch }) => {
                // Legacy host-only registry cannot safely map distinct port/account/tier
                // configs; rotate away from its epoch and republish the v3 layout.
                (active_identities, RegistryEpoch::fresh(prior_epoch), true)
            }
            Some(LoadedRegistry::Current(mut identities, prior_epoch)) => {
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
                    // Cumulative distinct identities exceeded 64: compact to currently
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
            let identity = AvailabilityIdentity::from(server);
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
            identity.hash_into(&mut hasher);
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

enum LoadedRegistry {
    Current(Vec<AvailabilityIdentity>, RegistryEpoch),
    Legacy { prior_epoch: Option<RegistryEpoch> },
}

fn parse_registry(data: &[u8]) -> Result<LoadedRegistry> {
    if data.get(..LEGACY_REGISTRY_MAGIC_V2.len()) == Some(LEGACY_REGISTRY_MAGIC_V2.as_slice()) {
        let mut cursor = LEGACY_REGISTRY_MAGIC_V2.len();
        let prior_epoch = read_u64(data, &mut cursor)
            .ok()
            .and_then(NonZeroU64::new)
            .map(RegistryEpoch);
        return Ok(LoadedRegistry::Legacy { prior_epoch });
    }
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
        let identity = AvailabilityIdentity::read_persisted(data, &mut cursor)?;
        if identities.contains(&identity) {
            anyhow::bail!("duplicate hybrid availability identity");
        }
        identities.push(identity);
    }
    if cursor != data.len() {
        anyhow::bail!("trailing hybrid availability registry bytes");
    }
    Ok(LoadedRegistry::Current(identities, epoch))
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
        identity.write_persisted(&mut data)?;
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
    if value.is_empty() {
        anyhow::bail!("hybrid availability identity field is empty");
    }
    write_optional_string(data, value)
}

fn write_optional_string(data: &mut Vec<u8>, value: &str) -> Result<()> {
    let bytes = value.as_bytes();
    if bytes.len() > MAX_REGISTRY_FIELD_BYTES {
        anyhow::bail!("hybrid availability identity field is too long");
    }
    data.extend_from_slice(&(u32::try_from(bytes.len())?).to_le_bytes());
    data.extend_from_slice(bytes);
    Ok(())
}

fn read_string(data: &[u8], cursor: &mut usize, field: &str) -> Result<String> {
    let value = read_optional_string(data, cursor, field)?;
    if value.is_empty() {
        anyhow::bail!("invalid hybrid availability {field} length");
    }
    Ok(value)
}

fn read_optional_string(data: &[u8], cursor: &mut usize, field: &str) -> Result<String> {
    let length = usize::try_from(read_u32(data, cursor)?)?;
    if length > MAX_REGISTRY_FIELD_BYTES {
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

fn read_u8(data: &[u8], cursor: &mut usize) -> Result<u8> {
    let byte = *data
        .get(*cursor)
        .ok_or_else(|| anyhow::anyhow!("truncated hybrid availability u8"))?;
    *cursor += 1;
    Ok(byte)
}

fn read_u16(data: &[u8], cursor: &mut usize) -> Result<u16> {
    let bytes = data
        .get(*cursor..cursor.saturating_add(size_of::<u16>()))
        .ok_or_else(|| anyhow::anyhow!("truncated hybrid availability u16"))?;
    *cursor += size_of::<u16>();
    Ok(u16::from_le_bytes(bytes.try_into()?))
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
        fn prop_availability_layout_deduplicates_identities_and_fingerprint_is_permutation_invariant(
            specs in proptest::collection::vec(
                (
                    0usize..4usize,
                    any::<bool>(),
                    any::<bool>(),
                    prop_oneof![Just(119u16), Just(563u16)],
                    prop_oneof![Just(None), Just(Some("alice")), Just(Some("bob"))],
                    0u8..=1u8,
                ),
                1..=16,
            ),
        ) {
            const BASE_HOSTS: [&str; 4] = [
                "news.alpha.example",
                "news.beta.example",
                "news.gamma.example",
                "192.0.2.10",
            ];

            let servers: Vec<Server> = specs
                .iter()
                .enumerate()
                .map(|(idx, &(host_idx, uppercase, trailing_dot, port, user, tier))| {
                    let mut host = BASE_HOSTS[host_idx].to_string();
                    if uppercase {
                        host = host.to_ascii_uppercase();
                    }
                    if trailing_dot {
                        host.push('.');
                    }
                    let mut builder = Server::builder(&host, Port::try_new(port).unwrap())
                        .name(format!("srv-{idx}"))
                        .tier(tier);
                    if let Some(username) = user {
                        builder = builder.username(username).password(format!("pass-{idx}"));
                    }
                    builder.build().unwrap()
                })
                .collect();

            let layout = AvailabilityLayout::from_servers(&servers).expect("layout fits 64 slots");
            let expected_unique: HashSet<(String, u16, Option<&str>, u8)> = specs
                .iter()
                .map(|&(host_idx, _, _, port, user, tier)| {
                    (BASE_HOSTS[host_idx].to_string(), port, user, tier)
                })
                .collect();
            prop_assert_eq!(layout.identity_count(), expected_unique.len());
            prop_assert!(layout.fingerprint() >= 1);

            // Only identical (canonical host, port, username, tier) tuples share one slot.
            for (i, &(host_i, _, _, port_i, user_i, tier_i)) in specs.iter().enumerate() {
                let slot_i = layout.slot_for_backend(BackendId::from_index(i));
                for (j, &(host_j, _, _, port_j, user_j, tier_j)) in specs.iter().enumerate() {
                    let slot_j = layout.slot_for_backend(BackendId::from_index(j));
                    let same_identity =
                        (host_i, port_i, user_i, tier_i) == (host_j, port_j, user_j, tier_j);
                    prop_assert_eq!(same_identity, slot_i == slot_j);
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
                let identity = AvailabilityIdentity::from(server);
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
