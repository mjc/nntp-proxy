//! Configuration loading from files and environment variables
//!
//! This module handles loading configuration from TOML files and environment variables,
//! with environment variables taking precedence for Docker/container deployments.

use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use std::fs;
use std::path::{Path, PathBuf};

use super::defaults;
use super::types::{Config, Server, UserCredentials};

type TomlTable = toml::map::Map<String, toml::Value>;
const CREDENTIALS_FILE_ENV: &str = "NNTP_PROXY_CREDENTIALS_FILE";

#[derive(Debug, Default, serde::Deserialize)]
struct CredentialsOverlay {
    #[serde(default)]
    servers: Vec<ServerCredentialsOverlay>,
    #[serde(default)]
    client_auth: ClientAuthCredentialsOverlay,
}

#[derive(serde::Deserialize)]
struct ServerCredentialsOverlay {
    name: String,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<String>,
}

impl std::fmt::Debug for ServerCredentialsOverlay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerCredentialsOverlay")
            .field("name", &self.name)
            .field("username", &self.username.as_ref().map(|_| "[redacted]"))
            .field("password", &self.password.as_ref().map(|_| "[redacted]"))
            .finish()
    }
}

#[derive(Debug, Default, serde::Deserialize)]
struct ClientAuthCredentialsOverlay {
    #[serde(default)]
    users: Vec<UserCredentials>,
}

fn table<'a>(value: &'a toml::Value, key: &str) -> Option<&'a TomlTable> {
    value.get(key)?.as_table()
}

fn table_has_key(value: &toml::Value, section: &str, key: &str) -> bool {
    table(value, section).is_some_and(|t| t.contains_key(key))
}

fn table_has_any_key(value: &toml::Value, section: &str, keys: &[&str]) -> bool {
    keys.iter().any(|key| table_has_key(value, section, key))
}

fn path_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut path = path.as_os_str().to_os_string();
    path.push(suffix);
    PathBuf::from(path)
}

fn line_and_column(content: &str, byte_offset: usize) -> (usize, usize) {
    let mut start = byte_offset.min(content.len());
    while start > 0 && !content.is_char_boundary(start) {
        start -= 1;
    }
    let prefix = content.get(..start).unwrap_or("");
    let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
    let col = prefix
        .rsplit_once('\n')
        .map_or(prefix, |(_, tail)| tail)
        .chars()
        .count()
        + 1;
    (line, col)
}

fn format_toml_parse_error(
    kind: &str,
    path: &str,
    content: &str,
    err: &toml::de::Error,
) -> anyhow::Error {
    match err.span() {
        Some(span) => {
            let (line, col) = line_and_column(content, span.start);
            anyhow::anyhow!(
                "Failed to parse {kind} '{path}' at line {line}, column {col} (invalid TOML or schema)"
            )
        }
        None => anyhow::anyhow!("Failed to parse {kind} '{path}' (invalid TOML or schema)"),
    }
}

fn apply_credentials_overlay(config: &mut Config, overlay_path: &str) -> Result<()> {
    let overlay_content = fs::read_to_string(overlay_path)
        .with_context(|| format!("Failed to read credentials overlay file '{overlay_path}'"))?;
    let overlay: CredentialsOverlay = toml::from_str(&overlay_content).map_err(|err| {
        format_toml_parse_error(
            "credentials overlay file",
            overlay_path,
            &overlay_content,
            &err,
        )
    })?;

    let mut seen_servers = std::collections::HashSet::with_capacity(overlay.servers.len());
    for server_overlay in overlay.servers {
        let server_name =
            crate::types::ServerName::try_new(server_overlay.name).map_err(|err| {
                anyhow::anyhow!(
                    "Invalid server name in credentials overlay '{overlay_path}': {err}"
                )
            })?;
        if !seen_servers.insert(server_name.clone()) {
            anyhow::bail!(
                "Credentials overlay '{}' contains duplicate server name '{}'",
                overlay_path,
                server_name.as_str()
            );
        }
        let server = config
            .servers
            .iter_mut()
            .find(|server| server.name == server_name)
            .with_context(|| {
                format!(
                    "Credentials overlay '{}' references unknown server '{}'",
                    overlay_path,
                    server_name.as_str()
                )
            })?;

        if let Some(username) = server_overlay.username {
            server.username = Some(username);
        }
        if let Some(password) = server_overlay.password {
            server.password = Some(password);
        }
    }

    for user in overlay.client_auth.users {
        if let Some(existing) = config
            .client_auth
            .users
            .iter_mut()
            .find(|existing| existing.username == user.username)
        {
            existing.password = user.password;
        } else {
            config.client_auth.users.push(user);
        }
    }

    Ok(())
}

fn apply_credentials_overlay_from_env<E: EnvProvider>(config: &mut Config, env: &E) -> Result<()> {
    let Some(overlay_path) = env.get(CREDENTIALS_FILE_ENV) else {
        return Ok(());
    };

    apply_credentials_overlay(config, &overlay_path)?;
    tracing::info!(
        "Loaded credentials overlay from '{}' via {}",
        overlay_path,
        CREDENTIALS_FILE_ENV
    );
    Ok(())
}

fn write_canonical_config(config_path: &str, config: &Config) -> Result<()> {
    let canonical =
        toml::to_string_pretty(config).context("Failed to serialize migrated config")?;
    let path = Path::new(config_path);
    let backup_path = path_with_suffix(path, ".bak");

    fs::copy(path, &backup_path)
        .with_context(|| format!("Failed to create backup config '{}'", backup_path.display()))?;

    let tmp_path = path_with_suffix(path, ".tmp");
    fs::write(&tmp_path, canonical).with_context(|| {
        format!(
            "Failed to write migrated config to temporary file '{}'",
            tmp_path.display()
        )
    })?;

    let original_permissions = fs::metadata(path)
        .with_context(|| format!("Failed to read config metadata '{}'", path.display()))?
        .permissions();
    fs::set_permissions(&tmp_path, original_permissions).with_context(|| {
        format!(
            "Failed to preserve config permissions on temporary file '{}'",
            tmp_path.display()
        )
    })?;

    fs::rename(&tmp_path, path).with_context(|| {
        format!(
            "Failed to atomically replace config '{}' with migrated schema",
            path.display()
        )
    })?;

    Ok(())
}

fn assign_from_table<T>(target: &mut T, source: &TomlTable, key: &str) -> bool
where
    T: DeserializeOwned,
{
    let Some(value) = source
        .get(key)
        .and_then(|value| value.clone().try_into::<T>().ok())
    else {
        return false;
    };

    *target = value;
    true
}

fn migrate_proxy_routing(config: &mut Config, raw: &toml::Value) -> bool {
    let Some(proxy) = table(raw, "proxy") else {
        return false;
    };

    let mut migrated = false;
    if !table_has_any_key(raw, "routing", &["mode", "routing_mode"]) {
        migrated |= assign_from_table(&mut config.routing.routing_mode, proxy, "routing_mode");
    }
    if !table_has_any_key(raw, "routing", &["backend_selection", "strategy"]) {
        migrated |= assign_from_table(
            &mut config.routing.backend_selection,
            proxy,
            "backend_selection",
        );
    }
    migrated
}

fn migrate_proxy_memory(config: &mut Config, raw: &toml::Value) -> bool {
    let Some(proxy) = table(raw, "proxy") else {
        return false;
    };

    let mut migrated = false;
    if !table_has_key(raw, "memory", "buffer_pool_count") {
        migrated |= assign_from_table(
            &mut config.memory.buffer_pool_count,
            proxy,
            "buffer_pool_count",
        );
    }
    if !table_has_key(raw, "memory", "capture_pool_count") {
        migrated |= assign_from_table(
            &mut config.memory.capture_pool_count,
            proxy,
            "capture_pool_count",
        );
    }
    migrated
}

fn migrate_cache_precheck(config: &mut Config, raw: &toml::Value) -> bool {
    if !table_has_key(raw, "routing", "adaptive_precheck")
        && let Some(cache) = table(raw, "cache")
        && assign_from_table(
            &mut config.routing.adaptive_precheck,
            cache,
            "adaptive_precheck",
        )
    {
        return true;
    }

    false
}

fn migrate_client_auth_users(config: &mut Config, raw: &toml::Value) -> bool {
    if !config.client_auth.users.is_empty() {
        return false;
    }

    let Some(client_auth) = table(raw, "client_auth") else {
        return false;
    };

    let Some(username) = client_auth
        .get("username")
        .and_then(|value| value.as_str())
        .map(str::to_owned)
    else {
        return false;
    };
    let Some(password) = client_auth
        .get("password")
        .and_then(|value| value.as_str())
        .map(str::to_owned)
    else {
        return false;
    };

    config
        .client_auth
        .users
        .push(UserCredentials { username, password });
    true
}

fn migrate_legacy_config(config: &mut Config, raw: &toml::Value) -> bool {
    // TODO(0.6): remove legacy schema migration after the 0.5 compatibility window.
    migrate_proxy_routing(config, raw)
        | migrate_proxy_memory(config, raw)
        | migrate_cache_precheck(config, raw)
        | migrate_client_auth_users(config, raw)
}

/// Environment variable getter trait for dependency injection
pub trait EnvProvider {
    fn get(&self, key: &str) -> Option<String>;
}

/// Standard environment provider using `std::env::var`
#[derive(Default)]
pub struct StdEnvProvider;

impl EnvProvider for StdEnvProvider {
    fn get(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }
}

fn env_non_empty<E: EnvProvider>(env: &E, key: &str) -> Option<String> {
    env.get(key).and_then(|value| {
        let trimmed = value.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

fn parse_env_bool<E: EnvProvider>(env: &E, key: &str, default: bool) -> Result<bool> {
    let Some(value) = env_non_empty(env, key) else {
        return Ok(default);
    };
    match value.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => anyhow::bail!(
            "Invalid boolean in {key}: '{value}' (expected true/false, 1/0, yes/no, or on/off)"
        ),
    }
}

fn parse_env_value<T, E>(env: &E, key: &str, default: T) -> Result<T>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
    E: EnvProvider,
{
    let Some(value) = env_non_empty(env, key) else {
        return Ok(default);
    };
    value
        .parse::<T>()
        .map_err(|err| anyhow::anyhow!("Invalid value in {key}: '{value}' ({err})"))
}

/// Parse server configuration from environment variables (pure function, easily testable)
///
/// # Arguments
/// * `index` - Server index (0, 1, 2, ...)
/// * `env` - Environment variable provider
///
/// # Errors
/// Returns an error if `NNTP_SERVER_<index>_HOST` or any non-empty server field
/// contains an invalid value or violates bounds.
///
/// # Returns
/// `Ok(Some(Server))` if `HOST` variable is set and valid, `Ok(None)` if unset.
pub fn parse_server_from_env<E: EnvProvider>(index: usize, env: &E) -> Result<Option<Server>> {
    // Check if this server index exists by looking for HOST
    let host_key = format!("NNTP_SERVER_{index}_HOST");
    let Some(raw_host) = env.get(&host_key) else {
        return Ok(None);
    };
    let host = crate::types::HostName::try_new(raw_host.clone())
        .with_context(|| format!("Invalid hostname in {host_key}: '{raw_host}'"))?;

    // Parse port
    let port_key = format!("NNTP_SERVER_{index}_PORT");
    let port_num = parse_env_value(env, &port_key, 119u16)?;
    let port = crate::types::Port::try_new(port_num)
        .with_context(|| format!("Invalid port in {port_key}: {port_num}"))?;

    // Get name (use default if unset or empty)
    let name_key = format!("NNTP_SERVER_{index}_NAME");
    let name_str = env_non_empty(env, &name_key).unwrap_or_else(|| format!("Server {index}"));
    let name = crate::types::ServerName::try_new(name_str.clone())
        .with_context(|| format!("Invalid server name in {name_key}: '{name_str}'"))?;

    // Optional fields (preserve password edge whitespace verbatim so exact backend secrets work)
    let username_key = format!("NNTP_SERVER_{index}_USERNAME");
    let username = env_non_empty(env, &username_key);

    let password_key = format!("NNTP_SERVER_{index}_PASSWORD");
    let password = env.get(&password_key).filter(|value| !value.is_empty());

    let max_conn_key = format!("NNTP_SERVER_{index}_MAX_CONNECTIONS");
    let max_conn_raw = parse_env_value(env, &max_conn_key, defaults::max_connections().get())?;
    let max_connections = crate::types::MaxConnections::try_new(max_conn_raw)
        .with_context(|| format!("Invalid max connections in {max_conn_key}: {max_conn_raw}"))?;

    // TLS configuration
    let use_tls_key = format!("NNTP_SERVER_{index}_USE_TLS");
    let use_tls = parse_env_bool(env, &use_tls_key, false)?;

    let tls_verify_key = format!("NNTP_SERVER_{index}_TLS_VERIFY_CERT");
    let tls_verify_cert = parse_env_bool(env, &tls_verify_key, defaults::tls_verify_cert())?;

    let tls_cert_path_key = format!("NNTP_SERVER_{index}_TLS_CERT_PATH");
    let tls_cert_path = env_non_empty(env, &tls_cert_path_key);

    // Connection keepalive (in seconds)
    let keepalive_key = format!("NNTP_SERVER_{index}_CONNECTION_KEEPALIVE");
    let connection_keepalive = match env_non_empty(env, &keepalive_key) {
        None => None,
        Some(value) => {
            let secs = value.parse::<u64>().map_err(|err| {
                anyhow::anyhow!("Invalid keepalive in {keepalive_key}: '{value}' ({err})")
            })?;
            Some(std::time::Duration::from_secs(secs))
        }
    };

    // Health check configuration
    let health_max_key = format!("NNTP_SERVER_{index}_HEALTH_CHECK_MAX_PER_CYCLE");
    let health_check_max_per_cycle =
        parse_env_value(env, &health_max_key, defaults::health_check_max_per_cycle())?;

    let health_timeout_key = format!("NNTP_SERVER_{index}_HEALTH_CHECK_POOL_TIMEOUT");
    let health_check_pool_timeout = match env_non_empty(env, &health_timeout_key) {
        None => defaults::health_check_pool_timeout(),
        Some(value) => {
            let secs = value.parse::<u64>().map_err(|err| {
                anyhow::anyhow!(
                    "Invalid health check pool timeout in {health_timeout_key}: '{value}' ({err})"
                )
            })?;
            std::time::Duration::from_secs(secs)
        }
    };

    let tier_key = format!("NNTP_SERVER_{index}_TIER");
    let tier = parse_env_value(env, &tier_key, 0u8)?;

    let stat_missing_key = format!("NNTP_SERVER_{index}_STAT_MISSING");
    let stat_missing = parse_env_value(env, &stat_missing_key, defaults::stat_missing())?;

    Ok(Some(Server {
        host,
        port,
        name,
        username,
        password,
        max_connections,
        stat_missing,
        use_tls,
        tls_verify_cert,
        tls_cert_path,
        connection_keepalive,
        replacement_cooldown: crate::config::defaults::replacement_cooldown_option(),
        health_check_max_per_cycle,
        health_check_pool_timeout,
        tier,
        compress: None,
        compress_level: None,
        backend_idle_timeout: crate::config::defaults::backend_idle_timeout(),
        backend_pipelining: crate::config::defaults::enable_pipelining(),
        pipeline_queue_depth: crate::config::defaults::pipeline_queue_depth(),
        pipeline_batch_size: crate::config::defaults::pipeline_batch_size(),
    }))
}

/// Load servers using a custom environment provider (testable version)
///
/// # Errors
/// Returns an error if any indexed `NNTP_SERVER_<index>_*` entry in the
/// contiguous prefix starting at index `0` is invalid.
pub fn load_servers_from_env_provider<E: EnvProvider>(env: &E) -> Result<Option<Vec<Server>>> {
    let mut servers = Vec::new();
    for index in 0.. {
        match parse_server_from_env(index, env)? {
            Some(server) => servers.push(server),
            None => break,
        }
    }

    if servers.is_empty() {
        Ok(None)
    } else {
        Ok(Some(servers))
    }
}

/// Check if any backend server environment variables are set
///
/// Returns true if at least `NNTP_SERVER_0_HOST` is set
#[must_use]
pub fn has_server_env_vars() -> bool {
    std::env::var("NNTP_SERVER_0_HOST").is_ok()
}

/// Load configuration from environment variables only
///
/// Used when no config file is present. Requires at least `NNTP_SERVER_0_HOST` to be set.
///
/// # Errors
///
/// Returns an error if no backend servers are configured via environment variables.
pub fn load_config_from_env() -> Result<Config> {
    load_config_from_env_provider(&StdEnvProvider)
}

fn load_config_from_env_provider<E: EnvProvider>(env: &E) -> Result<Config> {
    use anyhow::Context;

    let servers = load_servers_from_env_provider(env)?
        .context("No backend servers configured via environment variables. Set NNTP_SERVER_0_HOST, NNTP_SERVER_0_PORT, etc.")?;

    let mut config = Config {
        servers,
        ..Default::default()
    };

    apply_credentials_overlay_from_env(&mut config, env)?;

    // Validate the loaded configuration
    config.validate()?;

    Ok(config)
}

/// Load configuration from a TOML file, with environment variable overrides
///
/// Environment variables for backend servers take precedence over config file:
/// - `NNTP_SERVER_0_HOST`, `NNTP_SERVER_0_PORT`, `NNTP_SERVER_0_NAME`
/// - `NNTP_SERVER_1_HOST`, `NNTP_SERVER_1_PORT`, `NNTP_SERVER_1_NAME`
/// - etc.
///
/// This allows Docker/container deployments to override servers without
/// modifying the config file.
///
/// # Errors
/// Returns read/parsing or validation errors encountered while loading the
/// config. Legacy schema write-back failures are logged but do not prevent
/// startup because the migrated in-memory config can still be used.
pub fn load_config(config_path: &str) -> Result<Config> {
    load_config_with_env_provider(config_path, &StdEnvProvider)
}

fn load_config_with_env_provider<E: EnvProvider>(config_path: &str, env: &E) -> Result<Config> {
    use anyhow::Context;

    let config_content = std::fs::read_to_string(config_path)
        .with_context(|| format!("Failed to read config file '{config_path}'"))?;

    let raw_config: toml::Value = toml::from_str(&config_content).map_err(|err| {
        format_toml_parse_error("config file", config_path, &config_content, &err)
    })?;

    let mut config: Config = toml::from_str(&config_content).map_err(|err| {
        format_toml_parse_error("config file", config_path, &config_content, &err)
    })?;

    let mut file_config = config.clone();
    let migrated_file_config = if migrate_legacy_config(&mut file_config, &raw_config) {
        config = file_config.clone();
        Some(file_config)
    } else {
        None
    };

    // Check for environment variable server overrides after migration so
    // canonical file rewrites never discard container-provided backends.
    if let Some(env_servers) = load_servers_from_env_provider(env)? {
        tracing::info!(
            "Using {} backend server(s) from environment variables (overriding config file)",
            env_servers.len()
        );
        config.servers = env_servers;
    }

    apply_credentials_overlay_from_env(&mut config, env)?;

    // Validate the loaded configuration before persisting any migrated schema.
    config.validate()?;

    if let Some(migrated_config) = migrated_file_config {
        tracing::info!(
            "Migrating legacy configuration schema in '{}' to the new routing/cache/memory/client-auth layout",
            config_path
        );
        if let Err(error) = write_canonical_config(config_path, &migrated_config) {
            tracing::warn!(
                "Failed to write migrated config schema for '{}': {:#}. Continuing with migrated in-memory config.",
                config_path,
                error
            );
        }
    }

    Ok(config)
}

/// Configuration source
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigSource {
    /// Loaded from TOML file
    File,
    /// Loaded from environment variables
    Environment,
    /// Default config created (file doesn't exist)
    DefaultCreated,
}

impl ConfigSource {
    /// Get a human-readable description
    #[must_use]
    pub const fn description(&self) -> &'static str {
        match self {
            Self::File => "configuration file",
            Self::Environment => "environment variables",
            Self::DefaultCreated => "default configuration (created)",
        }
    }
}

/// Load configuration with automatic fallback logic
///
/// Attempts to load configuration in this order:
/// 1. If config file exists, load from file (with env var overrides)
/// 2. Else if environment variables exist (`NNTP_SERVER_*`), load from env
/// 3. Else create default config file and return default config
///
/// # Arguments
/// * `config_path` - Path to configuration file
///
/// # Returns
/// Tuple of (Config, `ConfigSource`) indicating where config came from
///
/// # Errors
/// Returns error if:
/// - Config file exists but can't be read or parsed
/// - Environment variables exist but are invalid
/// - Default config can't be created
pub fn load_config_with_fallback(config_path: &str) -> Result<(Config, ConfigSource)> {
    use anyhow::Context;

    // Check if config file exists
    if std::path::Path::new(config_path).exists() {
        match load_config(config_path) {
            Ok(config) => {
                tracing::info!("Loaded configuration from file: {}", config_path);
                return Ok((config, ConfigSource::File));
            }
            Err(e) => {
                tracing::error!(
                    "Failed to load existing config file '{}': {}",
                    config_path,
                    e
                );
                tracing::error!("Please check your config file syntax and try again");
                return Err(e);
            }
        }
    }

    // Config file doesn't exist - check for environment variables
    if has_server_env_vars() {
        match load_config_from_env() {
            Ok(config) => {
                tracing::info!(
                    "Using configuration from environment variables (no config file found)"
                );
                return Ok((config, ConfigSource::Environment));
            }
            Err(e) => {
                tracing::error!(
                    "Failed to load configuration from environment variables: {}",
                    e
                );
                return Err(e);
            }
        }
    }

    // No config file and no env vars - create default
    tracing::warn!(
        "Config file '{}' not found and no NNTP_SERVER_* environment variables set",
        config_path
    );
    tracing::warn!("Creating default config file - please edit it to add your backend servers");

    let default_config = create_default_config();
    let config_toml =
        toml::to_string_pretty(&default_config).context("Failed to serialize default config")?;

    std::fs::write(config_path, &config_toml)
        .with_context(|| format!("Failed to write default config to '{config_path}'"))?;

    tracing::info!("Created default config file: {}", config_path);
    Ok((default_config, ConfigSource::DefaultCreated))
}

/// Create a default configuration for examples/testing
#[must_use]
///
/// # Panics
/// Panics only if the hard-coded example hostname, port, or server name stop
/// satisfying their validated newtype constructors.
pub fn create_default_config() -> Config {
    Config {
        servers: vec![Server {
            host: crate::types::HostName::try_new("news.example.com".to_string())
                .expect("Valid hostname"),
            port: crate::types::Port::try_new(119).expect("Valid port"),
            name: crate::types::ServerName::try_new("Example News Server".to_string())
                .expect("Valid server name"),
            username: None,
            password: None,
            max_connections: defaults::max_connections(),
            stat_missing: defaults::stat_missing(),
            use_tls: false,
            tls_verify_cert: defaults::tls_verify_cert(),
            tls_cert_path: None,
            connection_keepalive: None,
            replacement_cooldown: defaults::replacement_cooldown_option(),
            health_check_max_per_cycle: defaults::health_check_max_per_cycle(),
            health_check_pool_timeout: defaults::health_check_pool_timeout(),
            tier: 0,
            compress: None,
            compress_level: None,
            backend_idle_timeout: defaults::backend_idle_timeout(),
            backend_pipelining: defaults::enable_pipelining(),
            pipeline_queue_depth: defaults::pipeline_queue_depth(),
            pipeline_batch_size: defaults::pipeline_batch_size(),
        }],
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{BackendSelectionStrategy, RoutingMode};
    use std::collections::HashMap;
    use std::io::Write;
    use tempfile::NamedTempFile;

    // Mock environment provider for testing
    struct MockEnv {
        vars: HashMap<String, String>,
    }

    impl MockEnv {
        fn new() -> Self {
            Self {
                vars: HashMap::new(),
            }
        }

        fn set(&mut self, key: impl Into<String>, value: impl Into<String>) -> &mut Self {
            self.vars.insert(key.into(), value.into());
            self
        }
    }

    impl EnvProvider for MockEnv {
        fn get(&self, key: &str) -> Option<String> {
            self.vars.get(key).cloned()
        }
    }

    #[test]
    fn test_parse_server_from_env_minimal() {
        let mut env = MockEnv::new();
        env.set("NNTP_SERVER_0_HOST", "news.example.com");

        let server = parse_server_from_env(0, &env).unwrap();
        assert!(server.is_some());

        let server = server.unwrap();
        assert_eq!(server.host.as_str(), "news.example.com");
        assert_eq!(server.port.get(), 119); // Default port
        assert_eq!(server.name.as_str(), "Server 0"); // Default name
        assert!(server.username.is_none());
        assert!(server.password.is_none());
    }

    #[test]
    fn test_parse_server_from_env_full() {
        let mut env = MockEnv::new();
        env.set("NNTP_SERVER_0_HOST", "secure.example.com")
            .set("NNTP_SERVER_0_PORT", "563")
            .set("NNTP_SERVER_0_NAME", "Secure News")
            .set("NNTP_SERVER_0_USERNAME", "testuser")
            .set("NNTP_SERVER_0_PASSWORD", "testpass")
            .set("NNTP_SERVER_0_MAX_CONNECTIONS", "20")
            .set("NNTP_SERVER_0_USE_TLS", "true")
            .set("NNTP_SERVER_0_TLS_VERIFY_CERT", "false");

        let server = parse_server_from_env(0, &env).unwrap().unwrap();
        assert_eq!(server.host.as_str(), "secure.example.com");
        assert_eq!(server.port.get(), 563);
        assert_eq!(server.name.as_str(), "Secure News");
        assert_eq!(server.username, Some("testuser".to_string()));
        assert_eq!(server.password, Some("testpass".to_string()));
        assert_eq!(server.max_connections.get(), 20);
        assert!(server.use_tls);
        assert!(!server.tls_verify_cert);
    }

    #[test]
    fn test_parse_server_from_env_no_host() {
        let env = MockEnv::new();
        let server = parse_server_from_env(0, &env).unwrap();
        assert!(server.is_none());
    }

    #[test]
    fn test_parse_server_from_env_invalid_port() {
        let mut env = MockEnv::new();
        env.set("NNTP_SERVER_0_HOST", "news.example.com")
            .set("NNTP_SERVER_0_PORT", "invalid");

        let err = parse_server_from_env(0, &env).unwrap_err();
        assert!(err.to_string().contains("NNTP_SERVER_0_PORT"));
    }

    #[test]
    fn test_parse_server_from_env_invalid_max_connections() {
        let mut env = MockEnv::new();
        env.set("NNTP_SERVER_0_HOST", "news.example.com")
            .set("NNTP_SERVER_0_MAX_CONNECTIONS", "not_a_number");

        let err = parse_server_from_env(0, &env).unwrap_err();
        assert!(err.to_string().contains("NNTP_SERVER_0_MAX_CONNECTIONS"));
    }

    #[test]
    fn test_parse_server_from_env_zero_max_connections() {
        let mut env = MockEnv::new();
        env.set("NNTP_SERVER_0_HOST", "news.example.com")
            .set("NNTP_SERVER_0_MAX_CONNECTIONS", "0");

        let err = parse_server_from_env(0, &env).unwrap_err();
        assert!(err.to_string().contains("NNTP_SERVER_0_MAX_CONNECTIONS"));
    }

    #[test]
    fn test_parse_server_from_env_keepalive() {
        let mut env = MockEnv::new();
        env.set("NNTP_SERVER_0_HOST", "news.example.com")
            .set("NNTP_SERVER_0_CONNECTION_KEEPALIVE", "300");

        let server = parse_server_from_env(0, &env).unwrap().unwrap();
        assert_eq!(
            server.connection_keepalive,
            Some(std::time::Duration::from_secs(300))
        );
    }

    #[test]
    fn test_parse_server_from_env_health_check_config() {
        let mut env = MockEnv::new();
        env.set("NNTP_SERVER_0_HOST", "news.example.com")
            .set("NNTP_SERVER_0_HEALTH_CHECK_MAX_PER_CYCLE", "5")
            .set("NNTP_SERVER_0_HEALTH_CHECK_POOL_TIMEOUT", "15");

        let server = parse_server_from_env(0, &env).unwrap().unwrap();
        assert_eq!(server.health_check_max_per_cycle, 5);
        assert_eq!(
            server.health_check_pool_timeout,
            std::time::Duration::from_secs(15)
        );
    }

    #[test]
    fn test_parse_server_from_env_tls_cert_path() {
        let mut env = MockEnv::new();
        env.set("NNTP_SERVER_0_HOST", "news.example.com")
            .set("NNTP_SERVER_0_USE_TLS", "true")
            .set("NNTP_SERVER_0_TLS_CERT_PATH", "/path/to/ca.pem");

        let server = parse_server_from_env(0, &env).unwrap().unwrap();
        assert!(server.use_tls);
        assert_eq!(server.tls_cert_path, Some("/path/to/ca.pem".to_string()));
    }

    #[test]
    fn test_load_servers_from_env_provider_empty() {
        let env = MockEnv::new();
        let servers = load_servers_from_env_provider(&env).unwrap();
        assert!(servers.is_none());
    }

    #[test]
    fn test_load_servers_from_env_provider_single() {
        let mut env = MockEnv::new();
        env.set("NNTP_SERVER_0_HOST", "news1.example.com");

        let servers = load_servers_from_env_provider(&env).unwrap();
        assert!(servers.is_some());

        let servers = servers.unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].host.as_str(), "news1.example.com");
    }

    #[test]
    fn test_load_servers_from_env_provider_multiple() {
        let mut env = MockEnv::new();
        env.set("NNTP_SERVER_0_HOST", "news1.example.com")
            .set("NNTP_SERVER_0_PORT", "119")
            .set("NNTP_SERVER_1_HOST", "news2.example.com")
            .set("NNTP_SERVER_1_PORT", "563")
            .set("NNTP_SERVER_1_USE_TLS", "true")
            .set("NNTP_SERVER_2_HOST", "news3.example.com");

        let servers = load_servers_from_env_provider(&env).unwrap();
        assert!(servers.is_some());

        let servers = servers.unwrap();
        assert_eq!(servers.len(), 3);
        assert_eq!(servers[0].host.as_str(), "news1.example.com");
        assert_eq!(servers[1].host.as_str(), "news2.example.com");
        assert_eq!(servers[2].host.as_str(), "news3.example.com");
        assert!(servers[1].use_tls);
        assert!(!servers[0].use_tls);
    }

    #[test]
    fn test_load_servers_from_env_provider_gaps() {
        let mut env = MockEnv::new();
        // Server 0 and 2 defined, but not 1 - should stop at 1
        env.set("NNTP_SERVER_0_HOST", "news1.example.com")
            .set("NNTP_SERVER_2_HOST", "news3.example.com");

        let servers = load_servers_from_env_provider(&env).unwrap();
        assert!(servers.is_some());

        let servers = servers.unwrap();
        // Should only get server 0, stops at first gap
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].host.as_str(), "news1.example.com");
    }

    #[test]
    fn test_parse_server_from_env_bool_variations() {
        let mut env = MockEnv::new();
        env.set("NNTP_SERVER_0_HOST", "news.example.com")
            .set("NNTP_SERVER_0_USE_TLS", "True")
            .set("NNTP_SERVER_0_TLS_VERIFY_CERT", "FALSE");

        let server = parse_server_from_env(0, &env).unwrap().unwrap();
        assert!(server.use_tls);
        assert!(!server.tls_verify_cert);
    }

    #[test]
    fn test_parse_server_from_env_correct_bool() {
        let mut env = MockEnv::new();
        env.set("NNTP_SERVER_0_HOST", "news.example.com")
            .set("NNTP_SERVER_0_USE_TLS", "true")
            .set("NNTP_SERVER_0_TLS_VERIFY_CERT", "false");

        let server = parse_server_from_env(0, &env).unwrap().unwrap();
        assert!(server.use_tls);
        assert!(!server.tls_verify_cert);
    }

    #[test]
    fn test_parse_server_from_env_stat_missing() {
        let mut env = MockEnv::new();
        env.set("NNTP_SERVER_0_HOST", "news.example.com")
            .set("NNTP_SERVER_0_STAT_MISSING", "3");

        let server = parse_server_from_env(0, &env).unwrap().unwrap();
        assert_eq!(server.stat_missing, 3);
    }

    #[test]
    fn test_parse_server_from_env_invalid_stat_missing_uses_default() {
        let mut env = MockEnv::new();
        env.set("NNTP_SERVER_0_HOST", "news.example.com")
            .set("NNTP_SERVER_0_STAT_MISSING", "not_a_number");

        let err = parse_server_from_env(0, &env).unwrap_err();
        assert!(err.to_string().contains("NNTP_SERVER_0_STAT_MISSING"));
    }

    #[test]
    fn test_config_source_description() {
        assert_eq!(ConfigSource::File.description(), "configuration file");
        assert_eq!(
            ConfigSource::Environment.description(),
            "environment variables"
        );
        assert_eq!(
            ConfigSource::DefaultCreated.description(),
            "default configuration (created)"
        );
    }

    #[test]
    fn test_config_source_equality() {
        assert_eq!(ConfigSource::File, ConfigSource::File);
        assert_ne!(ConfigSource::File, ConfigSource::Environment);
        assert_ne!(ConfigSource::Environment, ConfigSource::DefaultCreated);
    }

    #[test]
    fn test_load_config_with_fallback_creates_default() {
        use tempfile::NamedTempFile;

        let temp_file = NamedTempFile::new().unwrap();
        let path = temp_file.path().to_str().unwrap().to_string();

        // Remove the temp file so it doesn't exist
        drop(temp_file);

        // Should create default config
        let result = load_config_with_fallback(&path);
        assert!(result.is_ok());

        let (config, source) = result.unwrap();
        assert_eq!(source, ConfigSource::DefaultCreated);
        assert_eq!(config.servers.len(), 1);
        assert_eq!(config.servers[0].host.as_str(), "news.example.com");

        // Cleanup
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_load_config_with_fallback_reads_existing() {
        use std::io::Write;
        use tempfile::NamedTempFile;

        let mut temp_file = NamedTempFile::new().unwrap();

        // Write a valid config
        let config_content = r#"
[[servers]]
host = "test.example.com"
port = 119
name = "Test Server"
"#;
        temp_file.write_all(config_content.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        // Get path as owned string before borrowing for read
        let path = temp_file.path().to_str().unwrap().to_string();

        let result = load_config_with_fallback(&path);
        assert!(result.is_ok());

        let (config, source) = result.unwrap();
        assert_eq!(source, ConfigSource::File);
        assert_eq!(config.servers.len(), 1);
        assert_eq!(config.servers[0].host.as_str(), "test.example.com");
    }

    #[test]
    fn test_load_config_applies_credentials_overlay() {
        let mut config_file = NamedTempFile::new().unwrap();
        let config_content = r#"
[[servers]]
host = "news.example.com"
port = 563
name = "Primary"
use_tls = true

[proxy]
port = 8121
"#;
        config_file.write_all(config_content.as_bytes()).unwrap();
        config_file.flush().unwrap();

        let mut credentials_file = NamedTempFile::new().unwrap();
        let credentials_content = r#"
[[servers]]
name = "Primary"
username = "backend-user"
password = "backend-pass"

[[client_auth.users]]
username = "sabnzbd"
password = "client-pass"
"#;
        credentials_file
            .write_all(credentials_content.as_bytes())
            .unwrap();
        credentials_file.flush().unwrap();

        let mut env = MockEnv::new();
        env.set(
            CREDENTIALS_FILE_ENV,
            credentials_file.path().to_str().unwrap(),
        );

        let config =
            load_config_with_env_provider(config_file.path().to_str().unwrap(), &env).unwrap();

        assert_eq!(config.servers[0].username.as_deref(), Some("backend-user"));
        assert_eq!(config.servers[0].password.as_deref(), Some("backend-pass"));
        assert_eq!(config.client_auth.users.len(), 1);
        assert_eq!(config.client_auth.users[0].username, "sabnzbd");
        assert_eq!(config.client_auth.users[0].password, "client-pass");
    }

    #[test]
    fn test_load_config_overlay_updates_existing_client_auth_user() {
        let mut config_file = NamedTempFile::new().unwrap();
        let config_content = r#"
[[servers]]
host = "news.example.com"
port = 563
name = "Primary"

[[client_auth.users]]
username = "sabnzbd"
password = "old-pass"
"#;
        config_file.write_all(config_content.as_bytes()).unwrap();
        config_file.flush().unwrap();

        let mut credentials_file = NamedTempFile::new().unwrap();
        let credentials_content = r#"
[[client_auth.users]]
username = "sabnzbd"
password = "new-pass"
"#;
        credentials_file
            .write_all(credentials_content.as_bytes())
            .unwrap();
        credentials_file.flush().unwrap();

        let mut env = MockEnv::new();
        env.set(
            CREDENTIALS_FILE_ENV,
            credentials_file.path().to_str().unwrap(),
        );

        let config =
            load_config_with_env_provider(config_file.path().to_str().unwrap(), &env).unwrap();

        assert_eq!(config.client_auth.users.len(), 1);
        assert_eq!(config.client_auth.users[0].password, "new-pass");
    }

    #[test]
    fn test_load_config_overlay_errors_on_unknown_server() {
        let mut config_file = NamedTempFile::new().unwrap();
        let config_content = r#"
[[servers]]
host = "news.example.com"
port = 563
name = "Primary"
"#;
        config_file.write_all(config_content.as_bytes()).unwrap();
        config_file.flush().unwrap();

        let mut credentials_file = NamedTempFile::new().unwrap();
        let credentials_content = r#"
[[servers]]
name = "Missing"
username = "backend-user"
"#;
        credentials_file
            .write_all(credentials_content.as_bytes())
            .unwrap();
        credentials_file.flush().unwrap();

        let mut env = MockEnv::new();
        env.set(
            CREDENTIALS_FILE_ENV,
            credentials_file.path().to_str().unwrap(),
        );

        let error =
            load_config_with_env_provider(config_file.path().to_str().unwrap(), &env).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("references unknown server 'Missing'")
        );
    }

    #[test]
    fn test_load_config_overlay_and_config_parse_errors_redact_credentials() {
        let mut config_file = NamedTempFile::new().unwrap();
        writeln!(
            config_file,
            "[[servers]]\nhost = \"news.example.com\"\nport = 563\nname = \"Primary\""
        )
        .unwrap();
        config_file.flush().unwrap();

        let hostile_user = "hostile-overlay-parse-user";
        let hostile_pass = "hostile-overlay-parse-pass";

        // Inline table type mismatch + string-value type mismatch where serde's
        // default error message would otherwise echo the offending string value.
        for bad_overlay in [
            format!(
                "servers = [{{ name = 123, username = \"{hostile_user}\", password = \"{hostile_pass}\" }}]\n"
            ),
            format!("servers = [\"{hostile_pass}\"]\n"),
            format!("[client_auth]\nusers = \"{hostile_user}\"\n"),
            format!(
                "[[servers]]\nname = \"Primary\"\nusername = \"{hostile_user}\"\npassword = \"unclosed-{hostile_pass}\n"
            ),
        ] {
            let mut credentials_file = NamedTempFile::new().unwrap();
            credentials_file.write_all(bad_overlay.as_bytes()).unwrap();
            credentials_file.flush().unwrap();

            let mut env = MockEnv::new();
            env.set(
                CREDENTIALS_FILE_ENV,
                credentials_file.path().to_str().unwrap(),
            );

            let error = load_config_with_env_provider(config_file.path().to_str().unwrap(), &env)
                .unwrap_err();
            let rendered = format!("{error:#}");
            assert!(
                rendered.contains("Failed to parse credentials overlay file"),
                "unexpected overlay parse error: {rendered}"
            );
            assert!(
                !rendered.contains(hostile_user),
                "overlay parse error leaked username: {rendered}"
            );
            assert!(
                !rendered.contains(hostile_pass),
                "overlay parse error leaked password: {rendered}"
            );
        }

        // Main config parse errors with inline credentials must also omit secrets.
        for bad_config in [
            format!(
                "servers = [{{ host = \"news.example.com\", port = \"bad\", name = \"Primary\", username = \"{hostile_user}\", password = \"{hostile_pass}\" }}]\n"
            ),
            format!("servers = \"{hostile_pass}\"\n"),
        ] {
            let mut bad_cfg_file = NamedTempFile::new().unwrap();
            bad_cfg_file.write_all(bad_config.as_bytes()).unwrap();
            bad_cfg_file.flush().unwrap();

            let error = load_config_with_env_provider(
                bad_cfg_file.path().to_str().unwrap(),
                &MockEnv::new(),
            )
            .unwrap_err();
            let rendered = format!("{error:#}");
            assert!(
                rendered.contains("Failed to parse config file"),
                "unexpected config parse error: {rendered}"
            );
            assert!(
                !rendered.contains(hostile_user),
                "config parse error leaked username: {rendered}"
            );
            assert!(
                !rendered.contains(hostile_pass),
                "config parse error leaked password: {rendered}"
            );
        }
    }

    #[test]
    fn test_create_default_config() {
        let config = create_default_config();
        assert_eq!(config.servers.len(), 1);
        assert_eq!(config.servers[0].host.as_str(), "news.example.com");
        assert_eq!(config.servers[0].port.get(), 119);
        assert!(!config.servers[0].use_tls);
    }

    #[test]
    fn test_load_config_migrates_legacy_schema() {
        let mut temp_file = NamedTempFile::new().unwrap();

        let config_content = r#"
[[servers]]
host = "legacy.example.com"
port = 119
name = "Legacy Server"

[proxy]
routing_mode = "per-command"
backend_selection = "least-loaded"
buffer_pool_count = 64
capture_pool_count = 32

[cache]
max_capacity = "256mib"
ttl = 1800
cache_articles = true
adaptive_precheck = true
"#;
        temp_file.write_all(config_content.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let path = temp_file.path().to_str().unwrap().to_string();
        let config = load_config(&path).unwrap();

        assert_eq!(config.routing.routing_mode, RoutingMode::PerCommand);
        assert_eq!(
            config.routing.backend_selection,
            BackendSelectionStrategy::LeastLoaded
        );
        assert_eq!(config.memory.buffer_pool_count, 64);
        assert_eq!(config.memory.capture_pool_count, 32);
        assert!(config.routing.adaptive_precheck);
        let cache = config.cache.as_ref().unwrap();
        assert_eq!(cache.article_cache_capacity.get(), 256 * 1024 * 1024);
        assert_eq!(cache.article_cache_ttl_secs.as_secs(), 1800);
        assert!(cache.store_article_bodies);

        let migrated = std::fs::read_to_string(&path).unwrap();
        assert!(migrated.contains("[routing]"));
        assert!(migrated.contains("[memory]"));
        assert!(migrated.contains("mode = \"per-command\""));
        assert!(migrated.contains("buffer_pool_count = 64"));
        assert!(migrated.contains("capture_pool_count = 32"));
        assert!(migrated.contains("article_cache_capacity = 268435456"));
        assert!(migrated.contains("article_cache_ttl_secs = 1800"));
        assert!(migrated.contains("store_article_bodies = true"));

        let proxy_offset = migrated.find("[proxy]").unwrap();
        let routing_offset = migrated.find("[routing]").unwrap();
        let memory_offset = migrated.find("[memory]").unwrap();
        let cache_offset = migrated.find("[cache]").unwrap();
        let health_check_offset = migrated.find("[health_check]").unwrap();
        let client_auth_offset = migrated.find("[client_auth]").unwrap();
        let servers_offset = migrated.find("[[servers]]").unwrap();

        assert!(proxy_offset < routing_offset);
        assert!(routing_offset < memory_offset);
        assert!(memory_offset < cache_offset);
        assert!(cache_offset < health_check_offset);
        assert!(health_check_offset < client_auth_offset);
        assert!(client_auth_offset < servers_offset);

        let backup_path = format!("{path}.bak");
        assert!(std::path::Path::new(&backup_path).exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_load_config_preserves_file_mode_when_migrating() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let mut temp_file = NamedTempFile::new().unwrap();

        let config_content = r#"
[[servers]]
host = "legacy.example.com"
port = 119
name = "Legacy Server"

[proxy]
routing_mode = "per-command"
backend_selection = "least-loaded"
"#;
        temp_file.write_all(config_content.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let path = temp_file.path().to_path_buf();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

        load_config_with_env_provider(path.to_str().unwrap(), &MockEnv::new()).unwrap();

        let mode = std::fs::metadata(&path).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn test_load_config_preserves_env_server_overrides_after_migration() {
        let mut temp_file = NamedTempFile::new().unwrap();

        let config_content = r#"
[proxy]
routing_mode = "per-command"
backend_selection = "least-loaded"
buffer_pool_count = 64
capture_pool_count = 32
"#;
        temp_file.write_all(config_content.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let mut env = MockEnv::new();
        env.set("NNTP_SERVER_0_HOST", "env.example.com")
            .set("NNTP_SERVER_0_PORT", "563")
            .set("NNTP_SERVER_0_NAME", "Env Server")
            .set("NNTP_SERVER_0_USE_TLS", "true");

        let path = temp_file.path().to_str().unwrap().to_string();
        let config = load_config_with_env_provider(&path, &env).unwrap();

        assert_eq!(config.routing.routing_mode, RoutingMode::PerCommand);
        assert_eq!(config.servers.len(), 1);
        assert_eq!(config.servers[0].host.as_str(), "env.example.com");
        assert_eq!(config.servers[0].port.get(), 563);
        assert_eq!(config.servers[0].name.as_str(), "Env Server");
        assert!(config.servers[0].use_tls);
    }

    #[test]
    fn test_load_config_merges_legacy_proxy_routing_into_partial_routing_section() {
        let mut temp_file = NamedTempFile::new().unwrap();

        let config_content = r#"
[[servers]]
host = "legacy.example.com"
port = 119
name = "Legacy Server"

[proxy]
routing_mode = "per-command"
backend_selection = "least-loaded"

[routing]
adaptive_precheck = true
"#;
        temp_file.write_all(config_content.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let path = temp_file.path().to_str().unwrap().to_string();
        let config = load_config_with_env_provider(&path, &MockEnv::new()).unwrap();

        assert_eq!(config.routing.routing_mode, RoutingMode::PerCommand);
        assert_eq!(
            config.routing.backend_selection,
            BackendSelectionStrategy::LeastLoaded
        );
        assert!(config.routing.adaptive_precheck);

        let migrated = std::fs::read_to_string(&path).unwrap();
        assert!(migrated.contains("[routing]"));
        assert!(migrated.contains("mode = \"per-command\""));
        assert!(migrated.contains("backend_selection = \"least-loaded\""));
        assert!(migrated.contains("adaptive_precheck = true"));
    }

    #[test]
    fn test_load_config_merges_legacy_proxy_memory_into_partial_memory_section() {
        let mut temp_file = NamedTempFile::new().unwrap();

        let config_content = r#"
[[servers]]
host = "legacy.example.com"
port = 119
name = "Legacy Server"

[proxy]
buffer_pool_count = 64
capture_pool_count = 32

[memory]
socket_recv_buffer_size = 8388608
"#;
        temp_file.write_all(config_content.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let path = temp_file.path().to_str().unwrap().to_string();
        let config = load_config_with_env_provider(&path, &MockEnv::new()).unwrap();

        assert_eq!(config.memory.socket_recv_buffer_size, 8 * 1024 * 1024);
        assert_eq!(config.memory.buffer_pool_count, 64);
        assert_eq!(config.memory.capture_pool_count, 32);

        let migrated = std::fs::read_to_string(&path).unwrap();
        assert!(migrated.contains("[memory]"));
        assert!(migrated.contains("socket_recv_buffer_size = 8388608"));
        assert!(migrated.contains("buffer_pool_count = 64"));
        assert!(migrated.contains("capture_pool_count = 32"));
    }

    #[test]
    fn test_load_config_migrates_legacy_client_auth_single_user() {
        let mut temp_file = NamedTempFile::new().unwrap();

        let config_content = r#"
[[servers]]
host = "legacy.example.com"
port = 119
name = "Legacy Server"

[client_auth]
greeting = "201 auth required"
username = "legacy-user"
password = "legacy-pass"
"#;
        temp_file.write_all(config_content.as_bytes()).unwrap();
        temp_file.flush().unwrap();

        let path = temp_file.path().to_str().unwrap().to_string();
        let config = load_config_with_env_provider(&path, &MockEnv::new()).unwrap();

        assert_eq!(
            config.client_auth.greeting.as_deref(),
            Some("201 auth required")
        );
        assert_eq!(config.client_auth.users.len(), 1);
        assert_eq!(config.client_auth.users[0].username, "legacy-user");
        assert_eq!(config.client_auth.users[0].password, "legacy-pass");

        let migrated = std::fs::read_to_string(&path).unwrap();
        assert!(migrated.contains("[client_auth]"));
        assert!(migrated.contains("greeting = \"201 auth required\""));
        assert!(migrated.contains("[[client_auth.users]]"));
        assert!(migrated.contains("username = \"legacy-user\""));
        assert!(migrated.contains("password = \"legacy-pass\""));
    }

    #[test]
    fn test_load_config_uses_migrated_config_when_writeback_fails() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("config.toml");

        let config_content = r#"
[[servers]]
host = "legacy.example.com"
port = 119
name = "Legacy Server"

[proxy]
routing_mode = "per-command"
backend_selection = "least-loaded"
"#;
        std::fs::write(&path, config_content).unwrap();

        let backup_path = path_with_suffix(&path, ".bak");
        std::fs::create_dir(&backup_path).unwrap();

        let result = load_config_with_env_provider(path.to_str().unwrap(), &MockEnv::new());

        let config = result.unwrap();
        assert_eq!(config.routing.routing_mode, RoutingMode::PerCommand);
        assert_eq!(
            config.routing.backend_selection,
            BackendSelectionStrategy::LeastLoaded
        );
        assert_eq!(config.servers.len(), 1);
        assert_eq!(config.servers[0].host.as_str(), "legacy.example.com");
        assert!(backup_path.is_dir());
    }

    mod property_tests {
        use super::*;
        use proptest::prelude::*;

        fn ws_pad() -> impl Strategy<Value = String> {
            prop::collection::vec(prop_oneof![Just(' '), Just('\t')], 0..=3)
                .prop_map(|v| v.into_iter().collect())
        }

        fn bool_variant_strategy() -> impl Strategy<Value = (String, bool)> {
            prop_oneof![
                Just(("true", true)),
                Just(("false", false)),
                Just(("1", true)),
                Just(("0", false)),
                Just(("yes", true)),
                Just(("no", false)),
                Just(("on", true)),
                Just(("off", false)),
            ]
            .prop_flat_map(|(lit, expected)| {
                (any::<u64>(), ws_pad(), ws_pad(), Just(lit), Just(expected)).prop_map(
                    |(mask, l, r, lit, expected)| {
                        let cased: String = lit
                            .char_indices()
                            .map(|(i, c)| {
                                if c.is_ascii_alphabetic() && ((mask >> i) & 1) == 1 {
                                    c.to_ascii_uppercase()
                                } else {
                                    c
                                }
                            })
                            .collect();
                        (format!("{l}{cased}{r}"), expected)
                    },
                )
            })
        }

        fn invalid_non_empty_token() -> impl Strategy<Value = String> {
            prop_oneof![
                Just("abc".to_string()),
                Just("-1".to_string()),
                Just("maybe".to_string()),
                Just("99999999999999999999999".to_string()),
                "[a-zA-Z]{4,10}".prop_filter("not a valid boolean spelling", |s| {
                    !matches!(s.to_ascii_lowercase().as_str(), "true" | "false")
                }),
            ]
        }

        proptest! {
            #[test]
            fn prop_env_bool_spellings_and_whitespace_consistent(
                (use_tls_str, use_tls_expected) in bool_variant_strategy(),
                (verify_str, verify_expected) in bool_variant_strategy(),
                pad_l in ws_pad(),
                pad_r in ws_pad(),
                port in 1u16..=65535,
                max_conn in 1usize..=64,
                tier in 0u8..=255,
                stat_missing in 0u8..=255,
            ) {
                let mut env = MockEnv::new();
                env.set("NNTP_SERVER_0_HOST", format!("{pad_l}news.example.com{pad_r}"))
                    .set("NNTP_SERVER_0_PORT", format!("{pad_l}{port}{pad_r}"))
                    .set("NNTP_SERVER_0_NAME", format!("{pad_l}Primary{pad_r}"))
                    .set("NNTP_SERVER_0_MAX_CONNECTIONS", format!("{pad_l}{max_conn}{pad_r}"))
                    .set("NNTP_SERVER_0_USE_TLS", use_tls_str)
                    .set("NNTP_SERVER_0_TLS_VERIFY_CERT", verify_str)
                    .set("NNTP_SERVER_0_TIER", format!("{pad_l}{tier}{pad_r}"))
                    .set("NNTP_SERVER_0_STAT_MISSING", format!("{pad_l}{stat_missing}{pad_r}"));

                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    load_config_from_env_provider(&env)
                }));
                prop_assert!(res.is_ok(), "env parsing must not panic");
                let config = res.unwrap().expect("valid env config must parse");
                let server = &config.servers[0];
                prop_assert_eq!(server.host.as_str(), "news.example.com");
                prop_assert_eq!(server.port.get(), port);
                prop_assert_eq!(server.name.as_str(), "Primary");
                prop_assert_eq!(server.max_connections.get(), max_conn);
                prop_assert_eq!(server.use_tls, use_tls_expected);
                prop_assert_eq!(server.tls_verify_cert, verify_expected);
                prop_assert_eq!(server.tier, tier);
                prop_assert_eq!(server.stat_missing, stat_missing);
            }

            #[test]
            fn prop_env_empty_optional_values_keep_defaults(
                empty_ws in ws_pad(),
            ) {
                let mut env = MockEnv::new();
                env.set("NNTP_SERVER_0_HOST", "news.example.com")
                    .set("NNTP_SERVER_0_PORT", empty_ws.clone())
                    .set("NNTP_SERVER_0_NAME", empty_ws.clone())
                    .set("NNTP_SERVER_0_MAX_CONNECTIONS", empty_ws.clone())
                    .set("NNTP_SERVER_0_USE_TLS", empty_ws.clone())
                    .set("NNTP_SERVER_0_TLS_VERIFY_CERT", empty_ws.clone())
                    .set("NNTP_SERVER_0_CONNECTION_KEEPALIVE", empty_ws.clone())
                    .set("NNTP_SERVER_0_HEALTH_CHECK_MAX_PER_CYCLE", empty_ws.clone())
                    .set("NNTP_SERVER_0_HEALTH_CHECK_POOL_TIMEOUT", empty_ws.clone())
                    .set("NNTP_SERVER_0_TIER", empty_ws.clone())
                    .set("NNTP_SERVER_0_STAT_MISSING", empty_ws);

                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    load_config_from_env_provider(&env)
                }));
                prop_assert!(res.is_ok(), "empty optional env values must not panic");
                let config = res.unwrap().expect("empty optional env values should keep defaults");
                let server = &config.servers[0];
                prop_assert_eq!(server.port.get(), 119);
                prop_assert_eq!(server.name.as_str(), "Server 0");
                prop_assert_eq!(server.max_connections, defaults::max_connections());
                prop_assert!(!server.use_tls);
                prop_assert_eq!(server.tls_verify_cert, defaults::tls_verify_cert());
                prop_assert_eq!(server.connection_keepalive, None);
                prop_assert_eq!(server.health_check_max_per_cycle, defaults::health_check_max_per_cycle());
                prop_assert_eq!(server.health_check_pool_timeout, defaults::health_check_pool_timeout());
                prop_assert_eq!(server.tier, 0);
                prop_assert_eq!(server.stat_missing, defaults::stat_missing());
            }

            #[test]
            fn prop_env_invalid_non_empty_values_fail_without_panic_or_fallback(
                field in prop_oneof![
                    Just("PORT"),
                    Just("MAX_CONNECTIONS"),
                    Just("USE_TLS"),
                    Just("TLS_VERIFY_CERT"),
                    Just("CONNECTION_KEEPALIVE"),
                    Just("HEALTH_CHECK_MAX_PER_CYCLE"),
                    Just("HEALTH_CHECK_POOL_TIMEOUT"),
                    Just("TIER"),
                    Just("STAT_MISSING"),
                ],
                bad in invalid_non_empty_token(),
                zero_bounds in any::<bool>(),
            ) {
                let bad_val = if zero_bounds && matches!(field, "PORT" | "MAX_CONNECTIONS") {
                    "0".to_string()
                } else {
                    bad
                };
                let mut env = MockEnv::new();
                env.set("NNTP_SERVER_0_HOST", "news.example.com")
                    .set(format!("NNTP_SERVER_0_{field}"), bad_val.clone());

                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    load_config_from_env_provider(&env)
                }));
                prop_assert!(res.is_ok(), "invalid NNTP_SERVER_0_{field}={bad_val:?} panicked");
                prop_assert!(
                    res.unwrap().is_err(),
                    "invalid NNTP_SERVER_0_{field}={bad_val:?} must not silently fall back to defaults"
                );
            }

            #[test]
            fn prop_duplicate_server_names_fail_across_toml_env_and_overlay(
                name in "[a-zA-Z0-9_-]{1,12}",
                pad_l in ws_pad(),
                pad_r in ws_pad(),
            ) {
                let dup_name = format!("{pad_l}{name}{pad_r}");

                // 1. Env duplicate names
                let mut env = MockEnv::new();
                env.set("NNTP_SERVER_0_HOST", "news1.example.com")
                    .set("NNTP_SERVER_0_NAME", name.clone())
                    .set("NNTP_SERVER_1_HOST", "news2.example.com")
                    .set("NNTP_SERVER_1_NAME", dup_name.clone());
                let env_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    load_config_from_env_provider(&env)
                }));
                prop_assert!(env_res.is_ok(), "duplicate env server names must not panic");
                let env_err = env_res.unwrap().unwrap_err();
                prop_assert!(
                    env_err.to_string().contains("Duplicate backend server name"),
                    "expected duplicate server name error, got: {env_err:#}"
                );

                // 2. TOML duplicate names
                let mut cfg_file = NamedTempFile::new().unwrap();
                writeln!(
                    cfg_file,
                    "[[servers]]\nhost = \"a.example.com\"\nport = 119\nname = \"{name}\"\n\
                     [[servers]]\nhost = \"b.example.com\"\nport = 119\nname = \"{dup_name}\""
                )
                .unwrap();
                cfg_file.flush().unwrap();
                let toml_err = load_config_with_env_provider(
                    cfg_file.path().to_str().unwrap(),
                    &MockEnv::new(),
                )
                .unwrap_err();
                prop_assert!(
                    toml_err.to_string().contains("Duplicate backend server name"),
                    "expected duplicate server name error, got: {toml_err:#}"
                );

                // 3. Overlay duplicate server entries
                let mut base_file = NamedTempFile::new().unwrap();
                writeln!(
                    base_file,
                    "[[servers]]\nhost = \"a.example.com\"\nport = 119\nname = \"{name}\""
                )
                .unwrap();
                base_file.flush().unwrap();
                let mut overlay_file = NamedTempFile::new().unwrap();
                writeln!(
                    overlay_file,
                    "[[servers]]\nname = \"{name}\"\nusername = \"u1\"\npassword = \"p1\"\n\
                     [[servers]]\nname = \"{dup_name}\"\nusername = \"u2\"\npassword = \"p2\""
                )
                .unwrap();
                overlay_file.flush().unwrap();
                let mut overlay_env = MockEnv::new();
                overlay_env.set(CREDENTIALS_FILE_ENV, overlay_file.path().to_str().unwrap());
                let overlay_err = load_config_with_env_provider(
                    base_file.path().to_str().unwrap(),
                    &overlay_env,
                )
                .unwrap_err();
                prop_assert!(
                    overlay_err.to_string().contains("duplicate server name"),
                    "expected duplicate overlay server name error, got: {overlay_err:#}"
                );
            }

            #[test]
            fn prop_overlay_credentials_redacted_in_debug(
                username in "[A-Za-z0-9!#$%&*+?^_~-]{8,20}",
                password in "[A-Za-z0-9!#$%&*+?^_~-]{8,20}",
            ) {
                prop_assume!(username != password);
                prop_assume!(!username.to_ascii_lowercase().contains("redacted"));
                prop_assume!(!password.to_ascii_lowercase().contains("redacted"));

                let overlay = CredentialsOverlay {
                    servers: vec![ServerCredentialsOverlay {
                        name: "primary".to_string(),
                        username: Some(username.clone()),
                        password: Some(password.clone()),
                    }],
                    client_auth: ClientAuthCredentialsOverlay {
                        users: vec![UserCredentials {
                            username: username.clone(),
                            password: password.clone(),
                        }],
                    },
                };

                let compact = format!("{overlay:?}");
                let pretty = format!("{overlay:#?}");
                for rendered in [compact, pretty] {
                    prop_assert!(
                        !rendered.contains(&username),
                        "CredentialsOverlay leaked username: {rendered}"
                    );
                    prop_assert!(
                        !rendered.contains(&password),
                        "CredentialsOverlay leaked password: {rendered}"
                    );
                }

                // Inline overlay with an invalid empty server name and same-line secret must
                // fail ServerName validation without surfacing the TOML line / password.
                let mut base_file = NamedTempFile::new().unwrap();
                writeln!(
                    base_file,
                    "[[servers]]\nhost = \"a.example.com\"\nport = 119\nname = \"primary\""
                )
                .unwrap();
                base_file.flush().unwrap();
                let mut overlay_file = NamedTempFile::new().unwrap();
                writeln!(
                    overlay_file,
                    "servers = [{{ name = \"   \", username = \"{username}\", password = \"{password}\" }}]"
                )
                .unwrap();
                overlay_file.flush().unwrap();
                let mut env = MockEnv::new();
                env.set(CREDENTIALS_FILE_ENV, overlay_file.path().to_str().unwrap());
                let err = load_config_with_env_provider(base_file.path().to_str().unwrap(), &env)
                    .unwrap_err();
                let rendered_err = format!("{err:#}");
                prop_assert!(
                    !rendered_err.contains(&username),
                    "invalid overlay server name leaked inline username: {rendered_err}"
                );
                prop_assert!(
                    !rendered_err.contains(&password),
                    "invalid overlay server name leaked inline password: {rendered_err}"
                );
            }

            #[test]
            fn prop_parse_errors_redact_arbitrary_credentials_in_config_and_overlay(
                username in "secuser-[a-zA-Z0-9_@.-]{6,24}",
                password in "secpass-[a-zA-Z0-9_@.-]{6,24}",
                malformed_case in 0u8..4u8,
            ) {
                let mut base_file = NamedTempFile::new().unwrap();
                writeln!(
                    base_file,
                    "[[servers]]\nhost = \"news.example.com\"\nport = 563\nname = \"Primary\""
                )
                .unwrap();
                base_file.flush().unwrap();

                let bad_overlay = match malformed_case {
                    0 => format!(
                        "servers = [{{ name = 123, username = \"{username}\", password = \"{password}\" }}]\n"
                    ),
                    1 => format!("servers = [\"{password}\"]\n"),
                    2 => format!("[client_auth]\nusers = \"{username}\"\n"),
                    _ => format!(
                        "[[servers]]\nname = \"Primary\"\nusername = \"{username}\"\npassword = \"unclosed-{password}\n"
                    ),
                };
                let mut overlay_file = NamedTempFile::new().unwrap();
                overlay_file.write_all(bad_overlay.as_bytes()).unwrap();
                overlay_file.flush().unwrap();

                let mut env = MockEnv::new();
                env.set(CREDENTIALS_FILE_ENV, overlay_file.path().to_str().unwrap());
                let overlay_err =
                    load_config_with_env_provider(base_file.path().to_str().unwrap(), &env)
                        .unwrap_err();
                let rendered_overlay = format!("{overlay_err:#} | {overlay_err:?}");
                prop_assert!(!rendered_overlay.contains(&username));
                prop_assert!(!rendered_overlay.contains(&password));

                let bad_config = match malformed_case % 2 {
                    0 => format!(
                        "servers = [{{ host = \"news.example.com\", port = \"bad\", name = \"Primary\", username = \"{username}\", password = \"{password}\" }}]\n"
                    ),
                    _ => format!("servers = \"{password}\"\n"),
                };
                let mut bad_cfg_file = NamedTempFile::new().unwrap();
                bad_cfg_file.write_all(bad_config.as_bytes()).unwrap();
                bad_cfg_file.flush().unwrap();
                let cfg_err = load_config_with_env_provider(
                    bad_cfg_file.path().to_str().unwrap(),
                    &MockEnv::new(),
                )
                .unwrap_err();
                let rendered_cfg = format!("{cfg_err:#} | {cfg_err:?}");
                prop_assert!(!rendered_cfg.contains(&username));
                prop_assert!(!rendered_cfg.contains(&password));
            }
        }

        #[test]
        fn env_max_connections_above_semaphore_limit_returns_error_without_panic() {
            for raw in [
                tokio::sync::Semaphore::MAX_PERMITS.to_string(),
                usize::MAX.to_string(),
            ] {
                let mut env = MockEnv::new();
                env.set("NNTP_SERVER_0_HOST", "news.example.com");
                env.set("NNTP_SERVER_0_MAX_CONNECTIONS", raw);
                let mut empty_file = NamedTempFile::new().unwrap();
                writeln!(empty_file, "servers = []").unwrap();
                empty_file.flush().unwrap();
                let err = load_config_with_env_provider(empty_file.path().to_str().unwrap(), &env)
                    .unwrap_err();
                assert!(
                    err.to_string().contains("maximum supported pool size"),
                    "unexpected error for extreme max_connections: {err}"
                );
            }
        }
    }
}
