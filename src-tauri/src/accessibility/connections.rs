//! The accessibility connections of the runner's HTTP clients, its
//! Accessibility Explorer and its workflow runs.
//!
//! A client that asks for its own connection gets one [`AccessibilityManager`]
//! to itself, named by an id the runner makes. Its target, tree and refs cannot
//! be changed by another client. Requests without an id use one shared
//! connection.
//!
//! The registry's lock is held only to look a connection up; each connection
//! has a lock of its own, so a slow capture holds up nobody else.
//!
//! An own connection ends when its client disconnects it, or after
//! [`IDLE_LIMIT`] without a request. It always ends through
//! `AccessibilityManager::disconnect` on a task of the runtime, because an
//! adapter's `Drop` cannot await the release of its event registrations.
//!
//! The Explorer and each workflow run have a connection too, which has no id.
//! It never expires and does not count toward [`MAX_OWN_CONNECTIONS`]. The
//! Explorer's ends when it disconnects. A run's is reached only through the
//! [`RunConnection`] the run handed out, so two runs never share one, also when
//! both carry the same task run id. It ends with the run (see [`RunScope`]).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::task::JoinHandle;
use tracing::{info, warn};

use super::adapters::create_platform_adapter;
use super::traits::{ConnectionTarget, PlatformAdapter};
use super::AccessibilityManager;

/// How long an own connection lives without a request.
pub const IDLE_LIMIT: Duration = Duration::from_secs(15 * 60);

/// How often idle connections are looked for while any own connection exists.
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// How many own connections may be open at once.
pub const MAX_OWN_CONNECTIONS: usize = 32;

/// Makes the platform adapter of a new connection.
pub type AdapterFactory = Arc<dyn Fn() -> Box<dyn PlatformAdapter> + Send + Sync>;

/// The time idle connections are measured against.
pub type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// No open connection has this id: it was never given out, was disconnected,
/// or expired.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("No open accessibility connection has this connection_id; connect again")]
pub struct UnknownConnection;

/// Why no own connection was opened. None is left behind in either case.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error(
        "{MAX_OWN_CONNECTIONS} accessibility connections are already open; \
         disconnect one or wait until an unused one expires"
    )]
    LimitReached,
    #[error("{0}")]
    Connect(anyhow::Error),
}

/// A newly opened own connection.
#[derive(Debug)]
pub struct OpenedConnection {
    pub id: String,
    pub backend: &'static str,
}

/// The registry. Clones share the same connections.
#[derive(Clone)]
pub struct A11yConnections {
    inner: Arc<Inner>,
}

struct Inner {
    shared: Arc<Connection>,
    adapters: AdapterFactory,
    clock: Clock,
    own: Mutex<OwnConnections>,
    explorer: Mutex<Option<Arc<Connection>>>,
}

#[derive(Default)]
struct OwnConnections {
    open: HashMap<String, Arc<Connection>>,
    /// The task ending idle connections. It stops when `open` is empty.
    sweeper: Option<JoinHandle<()>>,
}

struct Connection {
    manager: tokio::sync::Mutex<AccessibilityManager>,
    /// Set when the connection leaves the registry, so that a request still
    /// waiting for `manager` does not use, or reconnect, what is being closed.
    ended: AtomicBool,
    activity: Mutex<Activity>,
}

struct Activity {
    /// Requests holding a [`ConnectionLease`], including those still waiting.
    users: usize,
    last_used: Instant,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Connection {
    fn new(manager: AccessibilityManager, now: Instant) -> Arc<Self> {
        Arc::new(Self {
            manager: tokio::sync::Mutex::new(manager),
            ended: AtomicBool::new(false),
            activity: Mutex::new(Activity {
                users: 0,
                last_used: now,
            }),
        })
    }

    fn is_expired(&self, now: Instant) -> bool {
        let activity = lock(&self.activity);
        activity.users == 0 && now.saturating_duration_since(activity.last_used) >= IDLE_LIMIT
    }

    /// Disconnect a connection that was taken out of the registry. Runs on its
    /// own task, so a caller that goes away does not stop it halfway. `None`
    /// outside a runtime, where only the adapter's `Drop` can clean up.
    fn end(self: Arc<Self>) -> Option<JoinHandle<anyhow::Result<()>>> {
        self.ended.store(true, Ordering::Release);
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            warn!("Accessibility connection dropped outside the runtime, not disconnected");
            return None;
        };
        Some(runtime.spawn(async move {
            let result = self.manager.lock().await.disconnect().await;
            if let Err(e) = &result {
                warn!("Ending an accessibility connection failed: {}", e);
            }
            result
        }))
    }
}

impl OwnConnections {
    /// Take out every connection that has been idle for [`IDLE_LIMIT`].
    fn take_expired(&mut self, now: Instant) -> Vec<Arc<Connection>> {
        let ids: Vec<String> = self
            .open
            .iter()
            .filter(|(_, connection)| connection.is_expired(now))
            .map(|(id, _)| id.clone())
            .collect();
        ids.iter().filter_map(|id| self.open.remove(id)).collect()
    }
}

/// Wait until a connection has ended, as [`Connection::end`] began it.
async fn ended(task: Option<JoinHandle<anyhow::Result<()>>>) -> anyhow::Result<()> {
    match task {
        Some(task) => task.await?,
        None => Ok(()),
    }
}

/// Not waited for: a disconnect that hangs must not hold up other clients.
fn end_expired(expired: Vec<Arc<Connection>>) {
    if !expired.is_empty() {
        info!("Ending {} idle accessibility connection(s)", expired.len());
    }
    for connection in expired {
        drop(connection.end());
    }
}

impl A11yConnections {
    /// Connections through this platform's adapter. Only the shared one saves
    /// refs to disk: the file is named after the backend alone, so own
    /// connections would overwrite each other's.
    pub fn native() -> Self {
        Self::with_shared(
            AccessibilityManager::new(),
            Arc::new(create_platform_adapter),
            Arc::new(Instant::now),
        )
    }

    /// Connections through `adapters`, timed by `clock`. For tests.
    pub fn with_adapters(adapters: AdapterFactory, clock: Clock) -> Self {
        let shared = AccessibilityManager::with_adapter(adapters());
        Self::with_shared(shared, adapters, clock)
    }

    fn with_shared(shared: AccessibilityManager, adapters: AdapterFactory, clock: Clock) -> Self {
        let now = clock();
        Self {
            inner: Arc::new(Inner {
                shared: Connection::new(shared, now),
                adapters,
                clock,
                own: Mutex::new(OwnConnections::default()),
                explorer: Mutex::new(None),
            }),
        }
    }

    /// The connection `id` names, or the shared one without an id. An unknown
    /// or expired id is an error and never means the shared connection.
    pub fn lease(&self, id: Option<&str>) -> Result<ConnectionLease, UnknownConnection> {
        let Some(id) = id else {
            return Ok(self.lease_of(self.inner.shared.clone()));
        };
        let mut own = lock(&self.inner.own);
        self.find(&mut own, id)
            .map(|connection| self.lease_of(connection))
    }

    /// Open an own connection to `target`.
    pub async fn open(
        &self,
        target: ConnectionTarget,
        timeout_ms: u64,
    ) -> Result<OpenedConnection, OpenError> {
        let id = uuid::Uuid::new_v4().to_string();
        let lease = {
            let now = (self.inner.clock)();
            let mut own = lock(&self.inner.own);
            end_expired(own.take_expired(now));
            if own.open.len() >= MAX_OWN_CONNECTIONS {
                return Err(OpenError::LimitReached);
            }
            let connection = self.private_connection();
            own.open.insert(id.clone(), connection.clone());
            self.ensure_sweeper(&mut own);
            self.lease_of(connection)
        };

        // Takes the entry back out if connecting fails, or if the caller goes
        // away meanwhile and so never learns the id.
        let mut unopened = Unopened {
            registry: self,
            id: Some(&id),
        };
        let backend = {
            let mut manager = lease
                .manager()
                .await
                .map_err(|e| OpenError::Connect(e.into()))?;
            manager
                .connect(target, timeout_ms)
                .await
                .map_err(OpenError::Connect)?;
            manager.backend_name()
        };
        unopened.id = None;
        drop(unopened);

        Ok(OpenedConnection { id, backend })
    }

    /// End the own connection `id`. It is gone for every later request even if
    /// the inner result says that disconnecting failed.
    pub async fn close(&self, id: &str) -> Result<anyhow::Result<()>, UnknownConnection> {
        let connection = {
            let mut own = lock(&self.inner.own);
            let connection = self.find(&mut own, id)?;
            own.open.remove(id);
            connection
        };
        Ok(ended(connection.end()).await)
    }

    /// The Explorer's connection, made on first use. It starts disconnected.
    pub fn explorer(&self) -> ConnectionLease {
        let connection = lock(&self.inner.explorer)
            .get_or_insert_with(|| self.private_connection())
            .clone();
        self.lease_of(connection)
    }

    /// End the Explorer's connection. The next use starts with a new one.
    pub async fn close_explorer(&self) -> anyhow::Result<()> {
        let connection = lock(&self.inner.explorer).take();
        ended(connection.and_then(Connection::end)).await
    }

    /// A connection for steps outside a [`RunScope`]. It ends when the last
    /// clone is dropped.
    pub fn run_connection(&self) -> RunConnection {
        RunConnection(Arc::new(RunShare {
            connections: self.clone(),
            state: Mutex::new(RunState::Unused),
        }))
    }

    /// Start a run with a connection of its own.
    pub fn start_run(&self) -> RunScope {
        RunScope(self.run_connection())
    }

    /// A new connection that no other client reads, not connected yet.
    fn private_connection(&self) -> Arc<Connection> {
        let manager = AccessibilityManager::with_adapter((self.inner.adapters)());
        Connection::new(manager, (self.inner.clock)())
    }

    /// Look `id` up, ending it first if it has expired but was not swept yet.
    fn find(
        &self,
        own: &mut OwnConnections,
        id: &str,
    ) -> Result<Arc<Connection>, UnknownConnection> {
        let connection = own.open.get(id).cloned().ok_or(UnknownConnection)?;
        if connection.is_expired((self.inner.clock)()) {
            own.open.remove(id);
            end_expired(vec![connection]);
            return Err(UnknownConnection);
        }
        Ok(connection)
    }

    fn lease_of(&self, connection: Arc<Connection>) -> ConnectionLease {
        lock(&connection.activity).users += 1;
        ConnectionLease {
            connection,
            clock: self.inner.clock.clone(),
        }
    }

    /// Start the idle check unless it is running.
    fn ensure_sweeper(&self, own: &mut OwnConnections) {
        if own.sweeper.as_ref().is_some_and(|task| !task.is_finished()) {
            return;
        }
        let registry = Arc::downgrade(&self.inner);
        own.sweeper = Some(tokio::spawn(async move {
            loop {
                tokio::time::sleep(SWEEP_INTERVAL).await;
                match registry.upgrade() {
                    Some(inner) if inner.sweep() => {}
                    _ => return,
                }
            }
        }));
    }
}

impl Inner {
    /// End idle connections. Returns whether any own connection is left; if
    /// not, the next `open` starts a new sweeper.
    fn sweep(&self) -> bool {
        let mut own = lock(&self.own);
        end_expired(own.take_expired((self.clock)()));
        if own.open.is_empty() {
            own.sweeper = None;
            return false;
        }
        true
    }
}

/// See [`A11yConnections::open`].
struct Unopened<'a> {
    registry: &'a A11yConnections,
    id: Option<&'a str>,
}

impl Drop for Unopened<'_> {
    fn drop(&mut self) {
        let Some(id) = self.id else { return };
        let connection = lock(&self.registry.inner.own).open.remove(id);
        if let Some(connection) = connection {
            drop(connection.end());
        }
    }
}

/// The connection of one run, shared by its step executors. Clones are the same
/// connection. It ends when the last one is dropped, or before that with the
/// run's [`RunScope`].
#[derive(Clone)]
pub struct RunConnection(Arc<RunShare>);

struct RunShare {
    connections: A11yConnections,
    state: Mutex<RunState>,
}

enum RunState {
    Unused,
    Open(Arc<Connection>),
    Ended,
}

impl RunConnection {
    /// The connection, made on first use. It starts disconnected. Fails after
    /// the run has ended.
    pub fn lease(&self) -> Result<ConnectionLease, UnknownConnection> {
        let connections = &self.0.connections;
        let mut state = lock(&self.0.state);
        let connection = match &*state {
            RunState::Open(connection) => connection.clone(),
            RunState::Unused => {
                let connection = connections.private_connection();
                *state = RunState::Open(connection.clone());
                connection
            }
            RunState::Ended => return Err(UnknownConnection),
        };
        Ok(connections.lease_of(connection))
    }
}

impl RunShare {
    fn end(&self) {
        let state = std::mem::replace(&mut *lock(&self.state), RunState::Ended);
        if let RunState::Open(connection) = state {
            drop(connection.end());
        }
    }
}

impl Drop for RunShare {
    fn drop(&mut self) {
        self.end();
    }
}

/// Held for as long as a run lasts. Dropping it ends the run's connection, also
/// if a step executor still holds it, and however the run is left: return,
/// error, panic, or a future that is dropped.
#[must_use = "dropping it ends the run's connection"]
pub struct RunScope(RunConnection);

impl RunScope {
    /// The connection to give to the run's step executors.
    pub fn connection(&self) -> RunConnection {
        self.0.clone()
    }
}

impl Drop for RunScope {
    fn drop(&mut self) {
        self.0 .0.end();
    }
}

/// One request's hold on a connection. While it exists the connection does not
/// expire, and the idle time starts when it is dropped.
pub struct ConnectionLease {
    connection: Arc<Connection>,
    clock: Clock,
}

impl ConnectionLease {
    /// Wait for the connection's manager. Fails if the connection was ended
    /// while this request waited.
    pub async fn manager(
        &self,
    ) -> Result<tokio::sync::MutexGuard<'_, AccessibilityManager>, UnknownConnection> {
        let manager = self.connection.manager.lock().await;
        if self.connection.ended.load(Ordering::Acquire) {
            return Err(UnknownConnection);
        }
        Ok(manager)
    }
}

impl Drop for ConnectionLease {
    fn drop(&mut self) {
        let now = (self.clock)();
        let mut activity = lock(&self.connection.activity);
        activity.users -= 1;
        activity.last_used = now;
    }
}

#[cfg(test)]
mod tests {
    use super::super::events::A11yEvent;
    use super::super::model::{InteractionPattern, UnifiedNode};
    use super::super::traits::{InteractionParams, InteractionResult};
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// Counts the adapters that are connected; "Slow" never finishes connecting.
    struct CountingAdapter {
        connected: bool,
        open: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl PlatformAdapter for CountingAdapter {
        fn backend_name(&self) -> &'static str {
            "counting"
        }

        async fn connect(&mut self, target: ConnectionTarget, _: u64) -> anyhow::Result<()> {
            self.connected = true;
            self.open.fetch_add(1, Ordering::SeqCst);
            if matches!(target, ConnectionTarget::WindowTitle(_)) {
                std::future::pending::<()>().await;
            }
            Ok(())
        }

        async fn disconnect(&mut self) -> anyhow::Result<()> {
            if std::mem::take(&mut self.connected) {
                self.open.fetch_sub(1, Ordering::SeqCst);
            }
            Ok(())
        }

        fn is_connected(&self) -> bool {
            self.connected
        }

        async fn capture_tree(&self, _: Option<u32>, _: bool) -> anyhow::Result<UnifiedNode> {
            Ok(UnifiedNode::default())
        }

        async fn subscribe_events(
            &self,
        ) -> anyhow::Result<Option<tokio::sync::mpsc::Receiver<A11yEvent>>> {
            Ok(None)
        }

        async fn interact(
            &self,
            _: u64,
            pattern: InteractionPattern,
            _: InteractionParams,
        ) -> anyhow::Result<InteractionResult> {
            Ok(InteractionResult::ok(pattern))
        }

        async fn supported_patterns(&self, _: u64) -> Vec<InteractionPattern> {
            vec![]
        }
    }

    /// A registry on tokio's (paused) time, and its count of connected adapters.
    fn registry() -> (A11yConnections, Arc<AtomicUsize>) {
        let open = Arc::new(AtomicUsize::new(0));
        let adapters: AdapterFactory = {
            let open = open.clone();
            Arc::new(move || -> Box<dyn PlatformAdapter> {
                Box::new(CountingAdapter {
                    connected: false,
                    open: open.clone(),
                })
            })
        };
        let clock: Clock = Arc::new(|| tokio::time::Instant::now().into_std());
        (A11yConnections::with_adapters(adapters, clock), open)
    }

    fn own_count(registry: &A11yConnections) -> usize {
        lock(&registry.inner.own).open.len()
    }

    fn is_sweeping(registry: &A11yConnections) -> bool {
        lock(&registry.inner.own).sweeper.is_some()
    }

    #[tokio::test(start_paused = true)]
    async fn the_idle_check_runs_while_own_connections_exist() {
        let (registry, open) = registry();
        assert!(!is_sweeping(&registry));

        for _ in 0..2 {
            registry.open(ConnectionTarget::Desktop, 1).await.unwrap();
            assert!(is_sweeping(&registry));

            tokio::time::sleep(IDLE_LIMIT - Duration::from_secs(1)).await;
            assert_eq!(own_count(&registry), 1);
            assert_eq!(open.load(Ordering::SeqCst), 1);

            tokio::time::sleep(SWEEP_INTERVAL * 2).await;
            assert_eq!(own_count(&registry), 0);
            assert_eq!(open.load(Ordering::SeqCst), 0);
            assert!(!is_sweeping(&registry));
        }
    }

    async fn connect(lease: &ConnectionLease) {
        let mut manager = lease.manager().await.unwrap();
        manager.connect(ConnectionTarget::Desktop, 1).await.unwrap();
    }

    /// Let the disconnects that nobody waits for run.
    async fn settle() {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_without_an_id_neither_expires_nor_counts_toward_the_limit() {
        let (registry, open) = registry();
        let run = registry.run_connection();
        connect(&run.lease().unwrap()).await;
        connect(&registry.explorer()).await;
        for _ in 0..MAX_OWN_CONNECTIONS {
            registry.open(ConnectionTarget::Desktop, 1).await.unwrap();
        }
        assert_eq!(open.load(Ordering::SeqCst), MAX_OWN_CONNECTIONS + 2);

        tokio::time::sleep(Duration::from_secs(20 * 60)).await;
        assert_eq!(own_count(&registry), 0);
        assert_eq!(open.load(Ordering::SeqCst), 2);
        for lease in [run.lease().unwrap(), registry.explorer()] {
            assert!(lease.manager().await.unwrap().is_connected());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_connection_lasts_until_its_last_clone_is_dropped() {
        let (registry, open) = registry();
        let first = registry.run_connection();
        let second = first.clone();
        connect(&first.lease().unwrap()).await;
        drop(first);
        settle().await;
        let lease = second.lease().unwrap();
        assert!(lease.manager().await.unwrap().is_connected());
        drop(lease);

        drop(second);
        settle().await;
        assert_eq!(open.load(Ordering::SeqCst), 0);
    }

    /// The run's executors, which outlive it here, do not keep it open.
    #[tokio::test(start_paused = true)]
    async fn a_runs_connection_is_gone_after_success_failure_cancel_and_panic() {
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Exit {
            Success,
            Failure,
            Cancel,
            Panic,
        }
        for exit in [Exit::Success, Exit::Failure, Exit::Cancel, Exit::Panic] {
            let (registry, open) = registry();
            let run = registry.start_run();
            let executor = run.connection();
            let task = tokio::spawn(async move {
                connect(&run.connection().lease().unwrap()).await;
                tokio::time::sleep(Duration::from_secs(10)).await;
                match exit {
                    Exit::Success => Ok(()),
                    Exit::Failure => Err("a step failed"),
                    Exit::Cancel => std::future::pending().await,
                    Exit::Panic => panic!("a step panicked"),
                }
            });
            settle().await;
            assert_eq!(open.load(Ordering::SeqCst), 1, "{exit:?}");

            if exit == Exit::Cancel {
                task.abort();
            }
            let left = task.await;
            assert_eq!(left.is_ok(), matches!(exit, Exit::Success | Exit::Failure));
            settle().await;
            assert_eq!(open.load(Ordering::SeqCst), 0, "{exit:?}");
            // A step that comes too late does not open it again.
            assert_eq!(executor.lease().err(), Some(UnknownConnection));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_explorer_can_connect_again_after_a_disconnect() {
        let (registry, open) = registry();
        for _ in 0..2 {
            connect(&registry.explorer()).await;
            assert_eq!(open.load(Ordering::SeqCst), 1);
            registry.close_explorer().await.unwrap();
            assert_eq!(open.load(Ordering::SeqCst), 0);
        }
        registry.close_explorer().await.unwrap();
    }

    #[test]
    fn only_the_shared_connection_saves_refs_to_disk() {
        let ambient = crate::ambient::test_support::IsolatedAmbient::new();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let refs = ambient.dir().join("a11y_refs");

        runtime.block_on(async {
            let adapters: AdapterFactory = Arc::new(|| -> Box<dyn PlatformAdapter> {
                Box::new(CountingAdapter {
                    connected: false,
                    open: Arc::default(),
                })
            });
            let registry = A11yConnections::with_shared(
                AccessibilityManager::saving_refs(adapters()),
                adapters,
                Arc::new(Instant::now),
            );
            let target = ConnectionTarget::Desktop;
            let own = registry.open(target, 1).await.unwrap().id;
            let run = registry.run_connection();
            for lease in [
                registry.lease(Some(&own)).unwrap(),
                run.lease().unwrap(),
                registry.explorer(),
            ] {
                read_and_disconnect(&lease).await;
            }
            assert!(!refs.exists());

            read_and_disconnect(&registry.lease(None).unwrap()).await;
            assert!(refs.join("counting.json").exists());
        });
    }

    async fn read_and_disconnect(lease: &ConnectionLease) {
        connect(lease).await;
        let mut manager = lease.manager().await.unwrap();
        manager.capture(None, false).await.unwrap();
        manager.disconnect().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_client_that_leaves_while_connecting_leaves_no_entry() {
        let (registry, open) = registry();
        let target = ConnectionTarget::WindowTitle("Slow".to_string());
        let connecting = registry.open(target, 1);
        let left = tokio::time::timeout(Duration::from_secs(1), connecting).await;
        assert!(left.is_err());

        assert_eq!(own_count(&registry), 0);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(open.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_waiting_for_an_ended_connection_does_not_revive_it() {
        let (registry, open) = registry();
        let id = registry
            .open(ConnectionTarget::Desktop, 1)
            .await
            .unwrap()
            .id;
        let busy = registry.lease(Some(&id)).unwrap();
        let waiting = registry.lease(Some(&id)).unwrap();
        let manager = busy.manager().await.unwrap();

        let (closed, late, ()) = tokio::join!(registry.close(&id), waiting.manager(), async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            drop(manager);
        });
        closed.unwrap().unwrap();
        assert_eq!(late.err(), Some(UnknownConnection));
        assert_eq!(open.load(Ordering::SeqCst), 0);
    }
}
