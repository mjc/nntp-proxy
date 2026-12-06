//! Serializable dashboard state shared between local and attached TUI modes.

use crate::metrics::{
    ActiveConnections, BackendHealthStatus, BackendStats, CacheEntries, CommandCount,
    DiskCacheStats, ErrorCount, MetricsSnapshot, PendingRequests, PipelineBatches,
    PipelineCommands, PipelineRequestsCompleted, PipelineRequestsQueued, StatefulSessions,
    UserActiveConnections, UserStats,
};
use crate::tui::app::{ThroughputPoint, ViewMode};
use crate::tui::system_stats::SystemStats;
use crate::types::{
    BackendToClientBytes, BytesPerSecondRate, BytesReceived, BytesSent, ClientToBackendBytes,
    HostName, MaxConnections, Port, ServerName, TotalConnections,
};
use arrayvec::ArrayString;
use std::fmt;
use std::fmt::Write as _;
use std::time::Duration;

macro_rules! buffer_count_type {
    ($(#[$meta:meta])* $name:ident) => {
        crate::count_newtype!($(#[$meta])* $name, usize);

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}", self.0)
            }
        }
    };
}

buffer_count_type!(
    /// Number of buffers available in the pool
    AvailableBuffers
);

buffer_count_type!(
    /// Number of buffers currently in use
    InUseBuffers
);

buffer_count_type!(
    /// Total number of buffers in the pool
    TotalBuffers
);

/// Snapshot of the I/O buffer pool used by the summary panel.
#[derive(Debug, Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
pub struct BufferPoolStats {
    pub available: AvailableBuffers,
    pub in_use: InUseBuffers,
    pub total: TotalBuffers,
}

/// A backend entry rendered in the backend list and chart panels.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BackendDisplay {
    pub host: HostName,
    pub port: Port,
    pub name: ServerName,
    pub max_connections: MaxConnections,
}

/// A backend entry rendered in the backend list and chart panels.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BackendView {
    pub server: BackendDisplay,
    pub stats: BackendStats,
    pub active_connections: ActiveConnections,
    pub health_status: BackendHealthStatus,
    pub pending_count: PendingRequests,
    pub load_ratio: Option<f64>,
    pub stateful_count: StatefulSessions,
    pub traffic_share: Option<f64>,
    pub history: Vec<ThroughputPoint>,
}

impl BackendView {
    #[must_use]
    pub fn latest_throughput(&self) -> Option<&ThroughputPoint> {
        self.history.last()
    }
}

/// A backend entry sent to attached dashboard clients.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RemoteBackendView {
    pub server: BackendDisplay,
    pub stats: BackendStats,
    pub active_connections: ActiveConnections,
    pub health_status: BackendHealthStatus,
    pub pending_count: PendingRequests,
    pub stateful_count: StatefulSessions,
    pub traffic_share: Option<f64>,
    pub history: Vec<ThroughputPoint>,
}

impl RemoteBackendView {
    #[must_use]
    pub fn latest_throughput(&self) -> Option<&ThroughputPoint> {
        self.history.last()
    }
}

/// Serialized user stats used by the dashboard payload.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DashboardUserStats {
    pub username: String,
    pub active_connections: UserActiveConnections,
    pub total_connections: TotalConnections,
    pub bytes_sent: BytesSent,
    pub bytes_received: BytesReceived,
    pub bytes_sent_per_sec: BytesPerSecondRate,
    pub bytes_received_per_sec: BytesPerSecondRate,
    pub total_commands: CommandCount,
    pub errors: ErrorCount,
}

impl DashboardUserStats {
    #[must_use]
    pub fn from_user_stats(user: &UserStats) -> Self {
        Self::from(user)
    }

    #[must_use]
    pub fn from_user_stats_with_active_connections(
        user: &UserStats,
        active_connections: UserActiveConnections,
    ) -> Self {
        Self {
            username: user.username.clone(),
            active_connections: cap_user_active_connections(
                active_connections,
                user.total_connections,
            ),
            total_connections: user.total_connections,
            bytes_sent: user.bytes_sent,
            bytes_received: user.bytes_received,
            bytes_sent_per_sec: user.bytes_sent_per_sec,
            bytes_received_per_sec: user.bytes_received_per_sec,
            total_commands: user.total_commands,
            errors: user.errors,
        }
    }

    #[must_use]
    pub const fn total_bytes(&self) -> u64 {
        self.bytes_sent
            .as_u64()
            .saturating_add(self.bytes_received.as_u64())
    }
}

impl From<&UserStats> for DashboardUserStats {
    fn from(user: &UserStats) -> Self {
        Self::from_user_stats_with_active_connections(user, user.active_connections)
    }
}

fn u64_to_usize_saturating(value: u64) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

fn clamp_percent(value: f64) -> f64 {
    if value.is_nan() {
        0.0
    } else {
        value.clamp(0.0, 100.0)
    }
}

fn cap_error_count(count: ErrorCount, limit: CommandCount) -> ErrorCount {
    ErrorCount::new(count.get().min(limit.get()))
}

fn cap_completed_requests_to_queued(
    completed: PipelineRequestsCompleted,
    queued: PipelineRequestsQueued,
) -> PipelineRequestsCompleted {
    PipelineRequestsCompleted::new(completed.get().min(queued.get()))
}

fn cap_pipeline_batches_to_commands(
    batches: PipelineBatches,
    commands: PipelineCommands,
) -> PipelineBatches {
    PipelineBatches::new(batches.get().min(commands.get()))
}

fn cap_user_active_connections(
    active: UserActiveConnections,
    total: TotalConnections,
) -> UserActiveConnections {
    UserActiveConnections::new(active.get().min(u64_to_usize_saturating(total.get())))
}

fn cap_active_connections(active: ActiveConnections, total: TotalConnections) -> ActiveConnections {
    ActiveConnections::new(active.get().min(u64_to_usize_saturating(total.get())))
}

fn cap_stateful_sessions(
    stateful: StatefulSessions,
    active: ActiveConnections,
) -> StatefulSessions {
    StatefulSessions::new(stateful.get().min(active.get()))
}

#[derive(Debug, Clone, Copy)]
struct ActiveConnectionBudget {
    remaining: usize,
}

impl ActiveConnectionBudget {
    #[must_use]
    const fn new(global_active: ActiveConnections) -> Self {
        Self {
            remaining: global_active.get(),
        }
    }

    fn take_user(&mut self, requested: UserActiveConnections) -> UserActiveConnections {
        let granted = requested.get().min(self.remaining);
        self.remaining -= granted;
        UserActiveConnections::new(granted)
    }
}

fn normalize_backend_stats(stats: &mut BackendStats) {
    cap_classified_errors_to_total_errors(stats);
}

fn cap_classified_errors_to_total_errors(stats: &mut BackendStats) {
    let errors_4xx = stats.errors_4xx.get().min(stats.errors.get());
    let remaining_errors = stats.errors.get().saturating_sub(errors_4xx);
    stats.errors_4xx = ErrorCount::new(errors_4xx);
    stats.errors_5xx = ErrorCount::new(stats.errors_5xx.get().min(remaining_errors));
}

trait BackendSnapshotView {
    fn stats_mut(&mut self) -> &mut BackendStats;
}

impl BackendSnapshotView for BackendView {
    fn stats_mut(&mut self) -> &mut BackendStats {
        &mut self.stats
    }
}

impl BackendSnapshotView for RemoteBackendView {
    fn stats_mut(&mut self) -> &mut BackendStats {
        &mut self.stats
    }
}

/// Serialized metrics used by the dashboard payload.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct DashboardMetrics {
    pub total_connections: TotalConnections,
    pub active_connections: ActiveConnections,
    pub stateful_sessions: StatefulSessions,
    pub client_to_backend_bytes: ClientToBackendBytes,
    pub backend_to_client_bytes: BackendToClientBytes,
    pub uptime: Duration,
    pub cache_entries: CacheEntries,
    pub cache_size_bytes: u64,
    pub cache_hit_rate: f64,
    pub disk_cache: Option<DiskCacheStats>,
    pub pipeline_batches: PipelineBatches,
    pub pipeline_commands: PipelineCommands,
    pub pipeline_requests_queued: PipelineRequestsQueued,
    pub pipeline_requests_completed: PipelineRequestsCompleted,
    #[serde(default)]
    pub in_flight_requests: PendingRequests,
}

impl DashboardMetrics {
    /// Enforce monotonic counter and percentage bounds across snapshot fields.
    #[must_use]
    pub fn normalized(mut self) -> Self {
        self.active_connections =
            cap_active_connections(self.active_connections, self.total_connections);
        self.stateful_sessions =
            cap_stateful_sessions(self.stateful_sessions, self.active_connections);
        self.pipeline_requests_completed = cap_completed_requests_to_queued(
            self.pipeline_requests_completed,
            self.pipeline_requests_queued,
        );
        self.pipeline_batches =
            cap_pipeline_batches_to_commands(self.pipeline_batches, self.pipeline_commands);
        self.cache_hit_rate = clamp_percent(self.cache_hit_rate);
        if let Some(stats) = &mut self.disk_cache {
            stats.disk_hit_rate = clamp_percent(stats.disk_hit_rate);
        }
        self
    }

    #[must_use]
    pub fn from_snapshot(snapshot: &MetricsSnapshot) -> Self {
        Self::from(snapshot)
    }

    #[must_use]
    pub fn format_uptime(&self) -> ArrayString<24> {
        let secs = self.uptime.as_secs();
        let hours = secs / 3600;
        let minutes = (secs % 3600) / 60;
        let seconds = secs % 60;

        let mut text = ArrayString::<24>::new();
        if hours > 0 {
            let _ = write!(&mut text, "{hours}h {minutes}m {seconds}s");
        } else if minutes > 0 {
            let _ = write!(&mut text, "{minutes}m {seconds}s");
        } else {
            let _ = write!(&mut text, "{seconds}s");
        }

        text
    }

    #[must_use]
    pub const fn total_bytes(&self) -> u64 {
        self.client_to_backend_bytes.as_u64() + self.backend_to_client_bytes.as_u64()
    }
}

impl From<&MetricsSnapshot> for DashboardMetrics {
    fn from(snapshot: &MetricsSnapshot) -> Self {
        Self {
            total_connections: snapshot.total_connections,
            active_connections: snapshot.active_connections,
            stateful_sessions: snapshot.stateful_sessions,
            client_to_backend_bytes: snapshot.client_to_backend_bytes,
            backend_to_client_bytes: snapshot.backend_to_client_bytes,
            uptime: snapshot.uptime,
            cache_entries: snapshot.cache_entries,
            cache_size_bytes: snapshot.cache_size_bytes,
            cache_hit_rate: snapshot.cache_hit_rate,
            disk_cache: snapshot.disk_cache,
            pipeline_batches: snapshot.pipeline_batches,
            pipeline_commands: snapshot.pipeline_commands,
            pipeline_requests_queued: snapshot.pipeline_requests_queued,
            pipeline_requests_completed: snapshot.pipeline_requests_completed,
            in_flight_requests: PendingRequests::ZERO,
        }
        .normalized()
    }
}

/// Full dashboard state, suitable for rendering locally or over websocket.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DashboardState {
    pub metrics: DashboardMetrics,
    pub backend_views: Vec<BackendView>,
    pub top_users: Vec<DashboardUserStats>,
    pub client_history: Vec<ThroughputPoint>,
    pub system_stats: SystemStats,
    pub view_mode: ViewMode,
    pub show_details: bool,
    pub log_lines: Vec<String>,
    pub buffer_pool: Option<BufferPoolStats>,
}

/// Slim dashboard state sent to attached dashboard clients.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RemoteDashboardState {
    pub metrics: DashboardMetrics,
    pub backend_views: Vec<RemoteBackendView>,
    pub top_users: Vec<DashboardUserStats>,
    pub latest_client_throughput: Option<ThroughputPoint>,
    pub system_stats: SystemStats,
    pub log_lines: Vec<String>,
}

impl DashboardState {
    /// Normalize top-level metrics, backend error counters, and user active counts.
    #[must_use]
    pub fn normalized(mut self) -> Self {
        self.metrics = self.metrics.normalized();
        normalize_backend_views(&mut self.backend_views);
        normalize_user_active_counts(&mut self.top_users, self.metrics.active_connections);
        self
    }

    #[must_use]
    fn backend_view(&self, backend_idx: usize) -> Option<&BackendView> {
        self.backend_views.get(backend_idx)
    }

    #[must_use]
    pub fn latest_client_throughput(&self) -> Option<&ThroughputPoint> {
        self.client_history.last()
    }

    #[must_use]
    pub fn latest_backend_throughput(&self, backend_idx: usize) -> Option<&ThroughputPoint> {
        self.backend_view(backend_idx)
            .and_then(BackendView::latest_throughput)
    }

    #[must_use]
    pub fn throughput_history(&self, backend_idx: usize) -> Option<&[ThroughputPoint]> {
        self.backend_view(backend_idx)
            .map(|view| view.history.as_slice())
    }

    #[must_use]
    pub fn backend_pending_count(&self, backend_idx: usize) -> PendingRequests {
        self.backend_view(backend_idx)
            .map_or(PendingRequests::ZERO, |view| view.pending_count)
    }

    #[must_use]
    pub fn backend_load_ratio(&self, backend_idx: usize) -> Option<f64> {
        self.backend_view(backend_idx)
            .and_then(|view| view.load_ratio)
    }

    #[must_use]
    pub fn backend_stateful_count(&self, backend_idx: usize) -> StatefulSessions {
        self.backend_view(backend_idx)
            .map_or(StatefulSessions::ZERO, |view| view.stateful_count)
    }

    #[must_use]
    pub fn backend_traffic_share(&self, backend_idx: usize) -> Option<f64> {
        self.backend_view(backend_idx)
            .and_then(|view| view.traffic_share)
    }

    #[must_use]
    pub fn buffer_pool(&self) -> Option<&BufferPoolStats> {
        self.buffer_pool.as_ref()
    }
}

impl RemoteDashboardState {
    /// Normalize top-level metrics, backend error counters, and user active counts.
    #[must_use]
    pub fn normalized(mut self) -> Self {
        self.metrics = self.metrics.normalized();
        normalize_backend_views(&mut self.backend_views);
        normalize_user_active_counts(&mut self.top_users, self.metrics.active_connections);
        self
    }

    #[must_use]
    fn backend_view(&self, backend_idx: usize) -> Option<&RemoteBackendView> {
        self.backend_views.get(backend_idx)
    }

    #[must_use]
    pub fn latest_client_throughput(&self) -> Option<&ThroughputPoint> {
        self.latest_client_throughput.as_ref()
    }

    #[must_use]
    pub fn backend_pending_count(&self, backend_idx: usize) -> PendingRequests {
        self.backend_view(backend_idx)
            .map_or(PendingRequests::ZERO, |view| view.pending_count)
    }

    #[must_use]
    pub fn backend_stateful_count(&self, backend_idx: usize) -> StatefulSessions {
        self.backend_view(backend_idx)
            .map_or(StatefulSessions::ZERO, |view| view.stateful_count)
    }

    #[must_use]
    pub fn backend_traffic_share(&self, backend_idx: usize) -> Option<f64> {
        self.backend_view(backend_idx)
            .and_then(|view| view.traffic_share)
    }
}

impl From<BackendView> for RemoteBackendView {
    fn from(view: BackendView) -> Self {
        Self {
            server: view.server,
            stats: view.stats,
            active_connections: view.active_connections,
            health_status: view.health_status,
            pending_count: view.pending_count,
            stateful_count: view.stateful_count,
            traffic_share: view.traffic_share,
            history: view.history,
        }
    }
}

impl From<DashboardState> for RemoteDashboardState {
    fn from(state: DashboardState) -> Self {
        Self {
            metrics: state.metrics,
            backend_views: state
                .backend_views
                .into_iter()
                .map(RemoteBackendView::from)
                .collect(),
            top_users: state.top_users,
            latest_client_throughput: state.client_history.last().cloned(),
            system_stats: state.system_stats,
            log_lines: state.log_lines,
        }
        .normalized()
    }
}

fn normalize_user_active_counts(
    users: &mut [DashboardUserStats],
    global_active: ActiveConnections,
) {
    let mut budget = ActiveConnectionBudget::new(global_active);
    users.iter_mut().for_each(|user| {
        let bounded = cap_user_active_connections(user.active_connections, user.total_connections);
        user.active_connections = budget.take_user(bounded);
        user.errors = cap_error_count(user.errors, user.total_commands);
    });
}

fn normalize_backend_views<T: BackendSnapshotView>(backends: &mut [T]) {
    backends.iter_mut().for_each(|backend| {
        normalize_backend_stats(backend.stats_mut());
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::{BackendHealthStatus, BackendStats, UserActiveConnections};
    use crate::tui::app::{ThroughputPoint, ViewMode};
    use crate::types::Port;
    use crate::types::tui::Throughput;

    fn sample_backend_view() -> BackendView {
        BackendView {
            server: BackendDisplay {
                host: HostName::try_new("backend.example.com".to_string()).unwrap(),
                port: Port::try_new(119).unwrap(),
                name: ServerName::try_new("Backend".to_string()).unwrap(),
                max_connections: MaxConnections::try_new(10).unwrap(),
            },
            stats: BackendStats::default(),
            active_connections: ActiveConnections::new(1),
            health_status: BackendHealthStatus::Healthy,
            pending_count: PendingRequests::new(2),
            load_ratio: Some(0.5),
            stateful_count: StatefulSessions::new(3),
            traffic_share: Some(42.0),
            history: vec![ThroughputPoint::new_backend(
                Throughput::new(1.0),
                Throughput::new(2.0),
                crate::types::tui::CommandsPerSecond::new(3.0),
            )],
        }
    }

    #[test]
    fn backend_accessors_handle_out_of_range_indices() {
        let state = DashboardState {
            metrics: DashboardMetrics::default(),
            backend_views: vec![sample_backend_view()],
            top_users: Vec::new(),
            client_history: Vec::new(),
            system_stats: SystemStats::default(),
            view_mode: ViewMode::Normal,
            show_details: false,
            log_lines: Vec::new(),
            buffer_pool: None,
        };

        assert!(state.latest_backend_throughput(1).is_none());
        assert!(state.throughput_history(1).is_none());
        assert_eq!(state.backend_pending_count(1), PendingRequests::ZERO);
        assert!(state.backend_load_ratio(1).is_none());
        assert_eq!(state.backend_stateful_count(1), StatefulSessions::ZERO);
        assert!(state.backend_traffic_share(1).is_none());
    }

    #[test]
    fn remote_dashboard_state_keeps_latest_client_point_and_drops_local_only_fields() {
        let latest_client =
            ThroughputPoint::new_client(Throughput::new(10.0), Throughput::new(20.0));
        let state = DashboardState {
            metrics: DashboardMetrics::default(),
            backend_views: vec![sample_backend_view()],
            top_users: Vec::new(),
            client_history: vec![
                ThroughputPoint::new_client(Throughput::new(1.0), Throughput::new(2.0)),
                latest_client.clone(),
            ],
            system_stats: SystemStats::default(),
            view_mode: ViewMode::LogFullscreen,
            show_details: true,
            log_lines: vec!["hello".to_string()],
            buffer_pool: Some(BufferPoolStats {
                available: AvailableBuffers::new(1),
                in_use: InUseBuffers::new(2),
                total: TotalBuffers::new(3),
            }),
        };

        let remote = RemoteDashboardState::from(state);

        assert_eq!(remote.backend_views.len(), 1);
        assert_eq!(remote.log_lines, vec!["hello".to_string()]);
        assert_eq!(
            remote
                .latest_client_throughput()
                .map(|point| point.sent_per_sec().get()),
            Some(latest_client.sent_per_sec().get())
        );
    }

    #[test]
    fn dashboard_user_stats_keeps_live_and_lifetime_connections_separate() {
        let user = crate::metrics::UserStats {
            username: "alice".to_string(),
            active_connections: UserActiveConnections::new(2),
            total_connections: crate::types::TotalConnections::new(9),
            ..Default::default()
        };

        let dashboard = DashboardUserStats::from_user_stats(&user);

        assert_eq!(dashboard.active_connections.get(), 2);
        assert_eq!(dashboard.total_connections.get(), 9);
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(64))]

        #[test]
        fn prop_dashboard_state_normalization_enforces_all_counter_bounds(
            total_conns in 0u64..=1_000u64,
            active_conns in 0usize..=2_000usize,
            stateful_sessions in 0usize..=2_000usize,
            cache_hit_rate in proptest::prop_oneof![
                -500.0f64..=500.0f64,
                proptest::strategy::Just(f64::NAN),
                proptest::strategy::Just(f64::INFINITY),
                proptest::strategy::Just(f64::NEG_INFINITY),
            ],
            pipe_batches in 0u64..=1_000u64,
            pipe_cmds in 0u64..=1_000u64,
            pipe_queued in 0u64..=1_000u64,
            pipe_completed in 0u64..=1_000u64,
            backends_raw in proptest::collection::vec(
                (0u64..=500u64, 0u64..=800u64, 0u64..=800u64, 0u64..=800u64),
                0..=6,
            ),
            users_raw in proptest::collection::vec(
                (0usize..=500usize, 0u64..=500u64, 0u64..=500u64, 0u64..=800u64),
                0..=8,
            ),
        ) {
            let backend_views: Vec<BackendView> = backends_raw
                .into_iter()
                .map(|(cmds, errs, e4, e5)| {
                    let mut view = sample_backend_view();
                    view.stats.total_commands = CommandCount::new(cmds);
                    view.stats.errors = ErrorCount::new(errs);
                    view.stats.errors_4xx = ErrorCount::new(e4);
                    view.stats.errors_5xx = ErrorCount::new(e5);
                    view
                })
                .collect();

            let top_users: Vec<DashboardUserStats> = users_raw
                .into_iter()
                .enumerate()
                .map(|(idx, (u_active, u_total, u_cmds, u_errs))| DashboardUserStats {
                    username: format!("u{idx}"),
                    active_connections: UserActiveConnections::new(u_active),
                    total_connections: TotalConnections::new(u_total),
                    bytes_sent: BytesSent::ZERO,
                    bytes_received: BytesReceived::ZERO,
                    bytes_sent_per_sec: BytesPerSecondRate::ZERO,
                    bytes_received_per_sec: BytesPerSecondRate::ZERO,
                    total_commands: CommandCount::new(u_cmds),
                    errors: ErrorCount::new(u_errs),
                })
                .collect();

            let raw_state = DashboardState {
                metrics: DashboardMetrics {
                    total_connections: TotalConnections::new(total_conns),
                    active_connections: ActiveConnections::new(active_conns),
                    stateful_sessions: StatefulSessions::new(stateful_sessions),
                    cache_hit_rate,
                    pipeline_batches: PipelineBatches::new(pipe_batches),
                    pipeline_commands: PipelineCommands::new(pipe_cmds),
                    pipeline_requests_queued: PipelineRequestsQueued::new(pipe_queued),
                    pipeline_requests_completed: PipelineRequestsCompleted::new(pipe_completed),
                    ..DashboardMetrics::default()
                },
                backend_views,
                top_users,
                client_history: Vec::new(),
                system_stats: SystemStats::default(),
                view_mode: ViewMode::Normal,
                show_details: false,
                log_lines: Vec::new(),
                buffer_pool: None,
            };

            let state = raw_state.normalized();

            proptest::prop_assert!(
                state.metrics.active_connections.get() as u64 <= state.metrics.total_connections.get()
            );
            proptest::prop_assert!(
                state.metrics.stateful_sessions.get() <= state.metrics.active_connections.get()
            );
            proptest::prop_assert!(
                state.metrics.pipeline_batches.get() <= state.metrics.pipeline_commands.get()
            );
            proptest::prop_assert!(
                state.metrics.pipeline_requests_completed.get()
                    <= state.metrics.pipeline_requests_queued.get()
            );
            proptest::prop_assert!(state.metrics.cache_hit_rate.is_finite());
            proptest::prop_assert!(
                (0.0..=100.0).contains(&state.metrics.cache_hit_rate)
            );

            for view in &state.backend_views {
                proptest::prop_assert!(view.stats.errors_4xx.get() <= view.stats.errors.get());
                proptest::prop_assert!(
                    view.stats
                        .errors_4xx
                        .get()
                        .saturating_add(view.stats.errors_5xx.get())
                        <= view.stats.errors.get()
                );
            }

            // Normalization must be idempotent.
            let again = state.clone().normalized();
            proptest::prop_assert_eq!(
                again.metrics.active_connections,
                state.metrics.active_connections
            );
            proptest::prop_assert_eq!(
                again.metrics.stateful_sessions,
                state.metrics.stateful_sessions
            );
            proptest::prop_assert_eq!(
                again.metrics.pipeline_batches,
                state.metrics.pipeline_batches
            );
            proptest::prop_assert_eq!(
                again.metrics.pipeline_requests_completed,
                state.metrics.pipeline_requests_completed
            );

            let mut total_user_active = 0usize;
            for user in &state.top_users {
                proptest::prop_assert!(user.errors.get() <= user.total_commands.get());
                proptest::prop_assert!(
                    user.active_connections.get() as u64 <= user.total_connections.get()
                );
                total_user_active += user.active_connections.get();
            }
            proptest::prop_assert!(total_user_active <= state.metrics.active_connections.get());
        }
    }
}
