//! Configuration validation
//!
//! This module provides validation logic for the configuration to ensure
//! all settings are valid before the proxy starts.

use anyhow::Result;
use std::time::Duration;

use super::types::{Config, Server};
use crate::cache::MAX_BACKENDS;
use crate::constants::pool::{MAX_RECOMMENDED_KEEPALIVE_SECS, MIN_RECOMMENDED_KEEPALIVE_SECS};

const MIN_RECOMMENDED_KEEPALIVE: Duration = Duration::from_secs(MIN_RECOMMENDED_KEEPALIVE_SECS);
const MAX_RECOMMENDED_KEEPALIVE: Duration = Duration::from_secs(MAX_RECOMMENDED_KEEPALIVE_SECS);
const MAX_SOCKET_BUFFER_SIZE: usize = u32::MAX as usize;

impl Config {
    /// Validate configuration for correctness
    ///
    /// Most validations are now enforced by type system (`NonZero` types, validated strings, etc.)
    /// This checks remaining semantic constraints:
    /// - At least one server configured
    /// - Keep-alive intervals are in recommended ranges
    ///
    /// # Errors
    /// Returns an error if semantic validation fails after deserialization.
    pub fn validate(&self) -> Result<()> {
        if self.servers.is_empty() {
            return Err(anyhow::anyhow!(
                "Configuration must have at least one server"
            ));
        }

        if self.servers.len() > MAX_BACKENDS {
            return Err(anyhow::anyhow!(
                "Configuration cannot have more than {MAX_BACKENDS} servers because article availability uses a usize bitmap. Found {} servers.",
                self.servers.len()
            ));
        }

        validate_socket_buffer_size(
            "memory.socket_recv_buffer_size",
            self.memory.socket_recv_buffer_size,
        )?;
        validate_socket_buffer_size(
            "memory.socket_send_buffer_size",
            self.memory.socket_send_buffer_size,
        )?;
        if self.routing.queue.backpressure.limits().is_none() {
            return Err(anyhow::anyhow!(
                "routing.queue.backpressure.hard_waiters_per_connection_percent must be >= soft_waiters_per_connection_percent"
            ));
        }
        if self.routing.article_lookup_timeout.is_zero() {
            return Err(anyhow::anyhow!(
                "routing.article_lookup_timeout must be > 0"
            ));
        }
        if self.routing.pipeline_write_idle_timeout.is_zero() {
            return Err(anyhow::anyhow!(
                "routing.pipeline_write_idle_timeout must be > 0"
            ));
        }

        let mut seen_names = std::collections::HashSet::with_capacity(self.servers.len());
        for server in &self.servers {
            if !seen_names.insert(server.name.as_str()) {
                return Err(anyhow::anyhow!(
                    "Duplicate backend server name '{}' (server names must be unique)",
                    server.name.as_str()
                ));
            }
            validate_server(server)?;
        }

        Ok(())
    }
}

fn validate_socket_buffer_size(field: &str, size: usize) -> Result<()> {
    if size > MAX_SOCKET_BUFFER_SIZE {
        return Err(anyhow::anyhow!(
            "{field} must be <= {MAX_SOCKET_BUFFER_SIZE} bytes because OS socket APIs accept u32 buffer sizes; found {size}"
        ));
    }

    Ok(())
}

/// Validate a single server configuration
fn validate_server(server: &Server) -> Result<()> {
    if server.username.is_some() != server.password.is_some() {
        return Err(anyhow::anyhow!(
            "backend '{}' username and password must be configured together",
            server.name.as_str()
        ));
    }

    if server.backend_pipelining && server.pipeline_batch_size == 0 {
        return Err(anyhow::anyhow!(
            "backend '{}' pipeline_batch_size must be >= 1 when backend_pipelining is enabled",
            server.name.as_str()
        ));
    }

    if server.backend_pipelining && server.pipeline_queue_depth == 0 {
        return Err(anyhow::anyhow!(
            "backend '{}' pipeline_queue_depth must be >= 1 when backend_pipelining is enabled",
            server.name.as_str()
        ));
    }

    let max_limit = crate::constants::pool::max_pool_connections_limit();
    if server.max_connections.get() > max_limit {
        return Err(anyhow::anyhow!(
            "backend '{}' max_connections {} exceeds maximum supported pool size ({max_limit})",
            server.name.as_str(),
            server.max_connections.get(),
        ));
    }

    // Name, host, port, max_connections validations now enforced by types:
    // - HostName/ServerName cannot be empty (validated at construction)
    // - Port cannot be 0 (NonZeroU16)
    // - max_connections cannot be 0 (NonZeroUsize via MaxConnections)

    // Warn if an enabled connection_keepalive is outside the recommended range.
    // Duration::ZERO disables periodic health checks.
    if let Some(keepalive) = server.connection_keepalive.filter(|d| !d.is_zero())
        && keepalive < MIN_RECOMMENDED_KEEPALIVE
    {
        tracing::warn!(
            "Server '{}' has connection_keepalive set to {:?} (< {:?}). \
             This may cause excessive health check traffic and connection churn. \
             Consider using at least {:?} or None to disable.",
            server.name.as_str(),
            keepalive,
            MIN_RECOMMENDED_KEEPALIVE,
            MIN_RECOMMENDED_KEEPALIVE
        );
    } else if let Some(keepalive) = server.connection_keepalive
        && keepalive > MAX_RECOMMENDED_KEEPALIVE
    {
        tracing::warn!(
            "Server '{}' has connection_keepalive set to {:?} (> {:?} / 5 minutes). \
             This may not detect stale connections quickly enough. Consider a lower value.",
            server.name.as_str(),
            keepalive,
            MAX_RECOMMENDED_KEEPALIVE
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Port;

    fn create_test_server(name: &str, keepalive: Option<Duration>) -> Server {
        let mut builder = Server::builder("localhost", Port::try_new(119).unwrap()).name(name);

        if let Some(ka) = keepalive {
            builder = builder.connection_keepalive(ka);
        }

        builder.build().unwrap()
    }

    #[test]
    fn test_validate_empty_config_fails() {
        let config = Config {
            servers: vec![],
            ..Default::default()
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn test_validate_single_server_succeeds() {
        let config = Config {
            servers: vec![create_test_server("test", None)],
            ..Default::default()
        };
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_validate_rejects_incomplete_backend_credentials() {
        let mut server = create_test_server("test", None);
        server.username = Some("user".to_owned());
        let config = Config {
            servers: vec![server],
            ..Default::default()
        };

        let error = config
            .validate()
            .expect_err("incomplete credentials must fail");
        assert!(error.to_string().contains("configured together"));
    }

    #[test]
    fn test_validate_eight_servers_succeeds() {
        let config = Config {
            servers: (0..8)
                .map(|i| create_test_server(&format!("server{i}"), None))
                .collect(),
            ..Default::default()
        };
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_validate_nine_servers_succeeds() {
        let config = Config {
            servers: (0..9)
                .map(|i| create_test_server(&format!("server{i}"), None))
                .collect(),
            ..Default::default()
        };
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_validate_more_than_bitmap_width_fails() {
        let config = Config {
            servers: (0..=MAX_BACKENDS)
                .map(|i| create_test_server(&format!("server{i}"), None))
                .collect(),
            ..Default::default()
        };

        let result = config.validate();
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("article availability uses a usize bitmap")
        );
    }

    #[test]
    fn test_validate_multiple_servers_succeeds() {
        let config = Config {
            servers: vec![
                create_test_server("server1", None),
                create_test_server("server2", None),
            ],
            ..Default::default()
        };
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_validate_oversized_socket_recv_buffer_fails() {
        let mut config = Config {
            servers: vec![create_test_server("test", None)],
            ..Default::default()
        };
        config.memory.socket_recv_buffer_size = MAX_SOCKET_BUFFER_SIZE + 1;

        let result = config.validate();
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("memory.socket_recv_buffer_size")
        );
    }

    #[test]
    fn test_validate_oversized_socket_send_buffer_fails() {
        let mut config = Config {
            servers: vec![create_test_server("test", None)],
            ..Default::default()
        };
        config.memory.socket_send_buffer_size = MAX_SOCKET_BUFFER_SIZE + 1;

        let result = config.validate();
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("memory.socket_send_buffer_size")
        );
    }

    #[test]
    fn test_validate_backpressure_hard_less_than_soft_fails() {
        let mut config = Config {
            servers: vec![create_test_server("test", None)],
            ..Default::default()
        };
        config
            .routing
            .queue
            .backpressure
            .soft_waiters_per_connection_percent =
            crate::types::QueuePressurePercent::try_new(60).unwrap();
        config
            .routing
            .queue
            .backpressure
            .hard_waiters_per_connection_percent =
            crate::types::QueuePressurePercent::try_new(50).unwrap();

        let result = config.validate();
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("hard_waiters_per_connection_percent")
        );
    }

    #[test]
    fn test_validate_zero_routing_timeouts_fail() {
        let mut config = Config {
            servers: vec![create_test_server("test", None)],
            ..Default::default()
        };
        config.routing.article_lookup_timeout = Duration::ZERO;
        let err = config
            .validate()
            .expect_err("zero article_lookup_timeout must fail validation");
        assert!(err.to_string().contains("routing.article_lookup_timeout"));

        let mut config = Config {
            servers: vec![create_test_server("test", None)],
            ..Default::default()
        };
        config.routing.pipeline_write_idle_timeout = Duration::ZERO;
        let err = config
            .validate()
            .expect_err("zero pipeline_write_idle_timeout must fail validation");
        assert!(
            err.to_string()
                .contains("routing.pipeline_write_idle_timeout")
        );
    }

    #[test]
    fn test_validate_server_with_recommended_keepalive() {
        let server = create_test_server("test", Some(Duration::from_secs(60)));
        assert!(validate_server(&server).is_ok());
    }

    #[test]
    fn test_validate_server_with_low_keepalive_warns() {
        // This should warn but not fail
        let server = create_test_server("test", Some(Duration::from_secs(5)));
        assert!(validate_server(&server).is_ok());
    }

    #[test]
    fn test_validate_server_with_high_keepalive_warns() {
        // This should warn but not fail
        let server = create_test_server("test", Some(Duration::from_secs(600)));
        assert!(validate_server(&server).is_ok());
    }

    #[test]
    fn test_validate_server_with_no_keepalive() {
        let server = create_test_server("test", None);
        assert!(validate_server(&server).is_ok());
    }

    #[test]
    fn test_validate_server_at_min_boundary() {
        let server = create_test_server("test", Some(MIN_RECOMMENDED_KEEPALIVE));
        assert!(validate_server(&server).is_ok());
    }

    #[test]
    fn test_validate_server_at_max_boundary() {
        let server = create_test_server("test", Some(MAX_RECOMMENDED_KEEPALIVE));
        assert!(validate_server(&server).is_ok());
    }

    mod property_tests {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn prop_duplicate_server_names_fail_validation(
                names in prop::collection::vec("[a-zA-Z0-9_-]{1,12}", 2..=8),
                pad_left in "[ \t]{0,3}",
                pad_right in "[ \t]{0,3}",
                dup_idx_a in 0usize..8,
                dup_idx_b in 0usize..8,
                force_dup in any::<bool>(),
            ) {
                let mut raw_names = names;
                if force_dup && raw_names.len() >= 2 {
                    let a = dup_idx_a % raw_names.len();
                    let mut b = dup_idx_b % raw_names.len();
                    if a == b {
                        b = (a + 1) % raw_names.len();
                    }
                    raw_names[b] = format!("{pad_left}{}{pad_right}", raw_names[a]);
                }

                let trimmed_unique: std::collections::HashSet<&str> =
                    raw_names.iter().map(|s| s.trim()).collect();
                let has_duplicate = trimmed_unique.len() != raw_names.len();

                let servers: Vec<Server> = raw_names
                    .iter()
                    .enumerate()
                    .map(|(idx, name)| {
                        Server::builder("localhost", Port::try_new(119 + (idx as u16)).unwrap())
                            .name(name.clone())
                            .build()
                            .unwrap()
                    })
                    .collect();

                let config = Config {
                    servers,
                    ..Default::default()
                };
                let res = config.validate();
                if has_duplicate {
                    prop_assert!(res.is_err(), "duplicate server names must fail validation: {:?}", raw_names);
                } else {
                    prop_assert!(res.is_ok(), "unique server names should pass validation: {:?} -> {:?}", raw_names, res);
                }
            }

            #[test]
            fn prop_validate_config_enforces_semantic_limits_across_mutations(
                server_count in prop_oneof![
                    Just(0usize),
                    1usize..=8usize,
                    Just(MAX_BACKENDS),
                    Just(MAX_BACKENDS + 1),
                ],
                has_user in any::<bool>(),
                has_pass in any::<bool>(),
                pipelining in any::<bool>(),
                batch_size in 0usize..=4usize,
                queue_depth in 0usize..=4usize,
                oversize_recv in any::<bool>(),
                oversize_send in any::<bool>(),
                oversize_max_conns in any::<bool>(),
                soft_pct in 1u16..=100u16,
                hard_pct in 1u16..=100u16,
            ) {
                let max_limit = crate::constants::pool::max_pool_connections_limit();
                let mut servers = Vec::with_capacity(server_count);
                for i in 0..server_count {
                    let mut server = Server::builder("localhost", Port::try_new(119 + (i as u16)).unwrap())
                        .name(format!("srv-{i}"))
                        .build()
                        .unwrap();
                    if i == 0 {
                        if has_user {
                            server.username = Some("user".to_string());
                        }
                        if has_pass {
                            server.password = Some("pass".to_string());
                        }
                        server.backend_pipelining = pipelining;
                        server.pipeline_batch_size = batch_size;
                        server.pipeline_queue_depth = queue_depth;
                        if oversize_max_conns {
                            server.max_connections =
                                crate::types::MaxConnections::try_new(max_limit.saturating_add(1))
                                    .unwrap();
                        }
                    }
                    servers.push(server);
                }

                let mut config = Config {
                    servers,
                    ..Default::default()
                };
                if oversize_recv {
                    config.memory.socket_recv_buffer_size = MAX_SOCKET_BUFFER_SIZE.saturating_add(1);
                }
                if oversize_send {
                    config.memory.socket_send_buffer_size = MAX_SOCKET_BUFFER_SIZE.saturating_add(1);
                }
                config
                    .routing
                    .queue
                    .backpressure
                    .soft_waiters_per_connection_percent =
                    crate::types::QueuePressurePercent::try_new(soft_pct).unwrap();
                config
                    .routing
                    .queue
                    .backpressure
                    .hard_waiters_per_connection_percent =
                    crate::types::QueuePressurePercent::try_new(hard_pct).unwrap();

                let expected_valid = (1..=MAX_BACKENDS).contains(&server_count)
                    && !oversize_recv
                    && !oversize_send
                    && hard_pct >= soft_pct
                    && (has_user == has_pass)
                    && (!pipelining || (batch_size >= 1 && queue_depth >= 1))
                    && !oversize_max_conns;

                let res = config.validate();
                prop_assert_eq!(
                    res.is_ok(),
                    expected_valid,
                    "validation result {:?} did not match expected_valid={}",
                    res,
                    expected_valid
                );
            }
        }

        #[test]
        fn max_connections_above_supported_limit_fails_validation() {
            for candidate in [
                crate::constants::pool::max_pool_connections_limit().saturating_add(1),
                tokio::sync::Semaphore::MAX_PERMITS,
                tokio::sync::Semaphore::MAX_PERMITS.saturating_add(1),
            ] {
                let server = Server::builder("localhost", Port::try_new(119).unwrap())
                    .name("too-large")
                    .max_connections(crate::types::MaxConnections::try_new(candidate).unwrap())
                    .build()
                    .unwrap();
                let config = Config {
                    servers: vec![server],
                    ..Default::default()
                };
                let err = config.validate().unwrap_err();
                assert!(
                    err.to_string().contains("maximum supported pool size"),
                    "unexpected error for {candidate}: {err}"
                );
            }
        }
    }
}
