//! Linux AT-SPI2 accessibility adapter.
//!
//! Uses the `atspi` crate (from odilia-app) for pure-Rust AT-SPI2 protocol
//! implementation via D-Bus (zbus). Connects to the accessibility bus, captures
//! element trees, and dispatches native interactions through AT-SPI interfaces.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{bail, Context};
use async_trait::async_trait;
use atspi::proxy::accessible::AccessibleProxy;
use atspi::proxy::action::ActionProxy;
use atspi::proxy::component::ComponentProxy;
use atspi::proxy::editable_text::EditableTextProxy;
use atspi::proxy::registry::RegistryProxy;
use atspi::proxy::value::ValueProxy;
use atspi::{AccessibilityConnection, CoordType, Interface, InterfaceSet, Role, State};
use tokio::sync::{mpsc, RwLock};
use tracing::{debug, trace, warn};
use zbus::proxy::CacheProperties;

use crate::accessibility::events::{A11yEvent, StructureChangeType};
use crate::accessibility::model::{
    InteractionPattern, NodeSource, TriBool, UnifiedBounds, UnifiedNode, UnifiedRole, UnifiedState,
};
use crate::accessibility::traits::{
    ConnectionTarget, InteractionParams, InteractionResult, PlatformAdapter,
};

/// AT-SPI D-Bus address for a remote accessible element.
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
struct AtspiAddress {
    bus_name: String,
    object_path: String,
}

/// The event strings the listener asks the AT-SPI registry to have
/// application bridges emit, in the `class:major:minor` form libatspi clients
/// pass to `RegisterEvent` (libatspi itself registers `object:children-changed`
/// and `object:state-changed:defunct` this way). Deliberately narrow: the
/// registry fans every registration out to every bridge on the bus, so a whole
/// class such as `Object:` would make every application emit every object
/// event for as long as the registration lives.
const REGISTRY_EVENTS: [&str; 3] = [
    "object:state-changed:focused",
    "object:children-changed",
    "focus:",
];

/// How long one `RegisterEvent` / `DeregisterEvent` call may take. The
/// registry is a single D-Bus service every client shares; a wedged one must
/// not hang `connect`, `disconnect` or `subscribe_events`. On elapse the call
/// is logged and abandoned (its reply, if any, is ignored).
const REGISTRY_CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

/// Where registry registrations go: the AT-SPI registry in production, a
/// recording fake in tests (so the deregistration paths are exercised
/// without a bus).
#[async_trait]
trait RegistrySink: Send + Sync + 'static {
    async fn register_event(&self, event: &'static str) -> anyhow::Result<()>;
    async fn deregister_event(&self, event: &'static str) -> anyhow::Result<()>;
}

#[async_trait]
impl RegistrySink for RegistryProxy<'static> {
    async fn register_event(&self, event: &'static str) -> anyhow::Result<()> {
        Ok(RegistryProxy::register_event(self, event).await?)
    }

    async fn deregister_event(&self, event: &'static str) -> anyhow::Result<()> {
        Ok(RegistryProxy::deregister_event(self, event).await?)
    }
}

/// The lock serializing registration and deregistration on one adapter (see
/// [`AtspiAdapter::subscribe_lock`]), and an owned guard of it.
type SubscribeLock = Arc<tokio::sync::Mutex<()>>;
type SubscribeGuard = tokio::sync::OwnedMutexGuard<()>;

/// The registry events one listener registered. Each `RegisterEvent` that
/// was not refused is tracked separately, so only those are deregistered.
///
/// Deregister with [`RegistryRegistrations::deregister`] where an `.await` is
/// possible; it pops each event only once its call has completed (or timed
/// out), so a cancelled deregistration leaves the rest to `Drop`. Dropping
/// the set with events left spawns their deregistration on the current tokio
/// runtime (best effort — the only path from a synchronous `Drop`). The
/// spawned task deregisters under the adapter's `subscribe_lock`: it takes
/// over the guard this set holds, if any (a cancelled `subscribe_events` or
/// stop), and otherwise acquires the lock first — so it can never interleave
/// with a `subscribe_events` registering the same event strings.
struct RegistryRegistrations {
    sink: Option<Arc<dyn RegistrySink>>,
    events: Vec<&'static str>,
    lock: Option<SubscribeLock>,
    /// The `subscribe_lock` guard, while this set is being registered or
    /// deregistered under it.
    held: Option<SubscribeGuard>,
}

impl RegistryRegistrations {
    /// No registrations (no bus, or nothing registered).
    fn none() -> Self {
        Self {
            sink: None,
            events: Vec::new(),
            lock: None,
            held: None,
        }
    }

    /// Register each of [`REGISTRY_EVENTS`] with `sink`, holding `guard`
    /// throughout (release it with [`Self::release_guard`]). A refusal is
    /// logged, not returned: the listener's match rules still receive
    /// whatever the bridges emit for other clients. An event is recorded
    /// before its call, so a cancellation or timeout mid-call still
    /// deregisters it (if the registry never recorded it, any error from that
    /// deregistration is logged and ignored); only an explicit refusal
    /// un-records it.
    async fn register(
        sink: Arc<dyn RegistrySink>,
        lock: SubscribeLock,
        guard: SubscribeGuard,
    ) -> Self {
        let mut this = Self {
            sink: Some(sink.clone()),
            events: Vec::with_capacity(REGISTRY_EVENTS.len()),
            lock: Some(lock),
            held: Some(guard),
        };
        for event in REGISTRY_EVENTS {
            this.events.push(event);
            match tokio::time::timeout(REGISTRY_CALL_TIMEOUT, sink.register_event(event)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    this.events.pop();
                    warn!("AT-SPI registry RegisterEvent({event}) failed: {e}");
                }
                Err(_) => warn!(
                    "AT-SPI registry RegisterEvent({event}) timed out after {REGISTRY_CALL_TIMEOUT:?}"
                ),
            }
        }
        this
    }

    /// Hand back the `subscribe_lock` guard this set holds.
    fn release_guard(&mut self) -> Option<SubscribeGuard> {
        self.held.take()
    }

    /// Deregister everything still registered, awaiting each call (bounded
    /// by [`REGISTRY_CALL_TIMEOUT`]). Each event is popped only after its
    /// call completes, so if this future is cancelled the remainder is
    /// deregistered by `Drop`.
    async fn deregister(&mut self) {
        let Some(sink) = self.sink.clone() else {
            self.events.clear();
            return;
        };
        while let Some(&event) = self.events.last() {
            deregister_one(sink.as_ref(), event).await;
            self.events.pop();
        }
    }
}

impl Drop for RegistryRegistrations {
    fn drop(&mut self) {
        let held = self.held.take();
        let events = std::mem::take(&mut self.events);
        let Some(sink) = self.sink.take() else {
            return;
        };
        if events.is_empty() {
            return;
        }
        let lock = self.lock.take();
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async move {
                    // Keep (or take) the lock until every event is
                    // deregistered, so a retrying `subscribe_events` cannot
                    // register in between and then be undone.
                    let _guard = match (held, lock) {
                        (Some(guard), _) => Some(guard),
                        (None, Some(lock)) => Some(lock.lock_owned().await),
                        (None, None) => None,
                    };
                    for event in events.iter().rev() {
                        deregister_one(sink.as_ref(), event).await;
                    }
                });
            }
            Err(_) => warn!(
                "AT-SPI registry events {events:?} not deregistered: no tokio runtime at drop"
            ),
        }
    }
}

/// One bounded `DeregisterEvent`; a failure or timeout is logged, never
/// returned (there is nothing a caller could do but carry on).
async fn deregister_one(sink: &dyn RegistrySink, event: &'static str) {
    match tokio::time::timeout(REGISTRY_CALL_TIMEOUT, sink.deregister_event(event)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => warn!("AT-SPI registry DeregisterEvent({event}) failed: {e}"),
        Err(_) => warn!(
            "AT-SPI registry DeregisterEvent({event}) timed out after {REGISTRY_CALL_TIMEOUT:?}"
        ),
    }
}

/// The running event listener: the task owning the match-rule streams, and
/// the registry registrations made for it. Both end together.
struct EventListener {
    task: tokio::task::JoinHandle<()>,
    registrations: RegistryRegistrations,
}

/// Linux AT-SPI2 adapter.
pub struct AtspiAdapter {
    connection: Option<AccessibilityConnection>,
    /// Root accessible of the target application (or the desktop root).
    root_address: Option<AtspiAddress>,
    /// Maps u64 handles to (bus_name, object_path) for proxy reconstruction.
    handle_table: Arc<RwLock<HashMap<u64, AtspiAddress>>>,
    /// Monotonic ref counter for node ref IDs.
    next_ref: AtomicU64,
    connected: AtomicBool,
    /// The event listener started by `subscribe_events`. Its task owns the
    /// match-rule streams, so aborting it drops them and zbus deregisters the
    /// rules; its registry registrations are deregistered with it. At most
    /// one exists: shut down before every re-subscribe, on
    /// `connect`/`disconnect`, and on drop. A `std` mutex because
    /// `subscribe_events` takes `&self`; never held across an `.await`.
    event_listener: Mutex<Option<EventListener>>,
    /// Serializes every registration and deregistration of registry events:
    /// `subscribe_events` holds it across stopping the old listener and
    /// registering for the new one, stops on `connect` / `disconnect` take
    /// it, and a deregistration spawned from `Drop` (cancellation, adapter
    /// drop) runs under it — taking over a cancelled caller's guard, or
    /// acquiring it first. So no deregistration can interleave with (and
    /// undo) a registration of the same event strings on this adapter.
    subscribe_lock: SubscribeLock,
}

impl Drop for AtspiAdapter {
    fn drop(&mut self) {
        // No `.await` here: the registrations deregister from their own Drop.
        drop(self.take_event_listener());
    }
}

impl Default for AtspiAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl AtspiAdapter {
    pub fn new() -> Self {
        Self {
            connection: None,
            root_address: None,
            handle_table: Arc::new(RwLock::new(HashMap::new())),
            next_ref: AtomicU64::new(1),
            connected: AtomicBool::new(false),
            event_listener: Mutex::new(None),
            subscribe_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    fn listener_slot(&self) -> std::sync::MutexGuard<'_, Option<EventListener>> {
        self.event_listener
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Take the listener out of its slot and abort its task (dropping the
    /// match-rule streams queues their removal from the bus). The returned
    /// registrations are still live; the caller deregisters or drops them.
    fn take_event_listener(&self) -> Option<RegistryRegistrations> {
        let taken = self.listener_slot().take();
        taken.map(|listener| {
            listener.task.abort();
            listener.registrations
        })
    }

    /// Stop the listener and await the deregistration of its registry
    /// events, under `subscribe_lock`.
    async fn stop_event_listener(&self) {
        let guard = self.subscribe_lock.clone().lock_owned().await;
        drop(self.stop_event_listener_locked(guard).await);
    }

    /// [`Self::stop_event_listener`] for a caller already holding the lock.
    /// The guard rides in the registrations while they deregister, so if this
    /// future is cancelled their `Drop` finishes the job still holding it;
    /// on completion the guard is handed back.
    async fn stop_event_listener_locked(&self, guard: SubscribeGuard) -> SubscribeGuard {
        let Some(mut registrations) = self.take_event_listener() else {
            return guard;
        };
        registrations.held = Some(guard);
        registrations.deregister().await;
        registrations
            .release_guard()
            .expect("the guard was stored above and only Drop takes it")
    }

    /// Put `listener` in the slot. Anything it displaces (only possible if a
    /// caller bypassed `subscribe_lock`) is aborted, and its registrations
    /// deregister on drop.
    fn install_event_listener(&self, listener: EventListener) {
        let displaced = self.listener_slot().replace(listener);
        if let Some(old) = displaced {
            old.task.abort();
        }
    }

    /// Allocate a new platform handle and store the address mapping.
    async fn register_handle(&self, addr: AtspiAddress) -> u64 {
        let handle = super::next_handle();
        self.handle_table.write().await.insert(handle, addr);
        handle
    }

    /// Allocate a new ref ID like "@e1", "@e2", etc.
    fn alloc_ref(&self) -> String {
        let id = self.next_ref.fetch_add(1, Ordering::Relaxed);
        format!("@e{id}")
    }

    /// Look up a stored address by handle.
    async fn lookup_handle(&self, handle: u64) -> anyhow::Result<AtspiAddress> {
        self.handle_table
            .read()
            .await
            .get(&handle)
            .cloned()
            .context(format!("No AT-SPI element registered for handle {handle}"))
    }

    /// Get the zbus connection from the accessibility connection.
    fn zbus_conn(&self) -> anyhow::Result<&zbus::Connection> {
        self.connection
            .as_ref()
            .map(|c| c.connection())
            .context("Not connected to AT-SPI bus")
    }

    /// Build an AccessibleProxy for a given address. Uses `CacheProperties::No`
    /// to avoid stale D-Bus property caches for dynamic UI elements.
    async fn accessible_proxy<'a>(
        &self,
        addr: &'a AtspiAddress,
    ) -> anyhow::Result<AccessibleProxy<'a>> {
        let conn = self.zbus_conn()?;
        let proxy = AccessibleProxy::builder(conn)
            .destination(addr.bus_name.as_str())?
            .path(addr.object_path.as_str())?
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .context("Failed to build AccessibleProxy")?;
        Ok(proxy)
    }

    /// Build an ActionProxy for the given address.
    async fn action_proxy<'a>(&self, addr: &'a AtspiAddress) -> anyhow::Result<ActionProxy<'a>> {
        let conn = self.zbus_conn()?;
        let proxy = ActionProxy::builder(conn)
            .destination(addr.bus_name.as_str())?
            .path(addr.object_path.as_str())?
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .context("Failed to build ActionProxy")?;
        Ok(proxy)
    }

    /// Build a ComponentProxy for the given address.
    async fn component_proxy<'a>(
        &self,
        addr: &'a AtspiAddress,
    ) -> anyhow::Result<ComponentProxy<'a>> {
        let conn = self.zbus_conn()?;
        let proxy = ComponentProxy::builder(conn)
            .destination(addr.bus_name.as_str())?
            .path(addr.object_path.as_str())?
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .context("Failed to build ComponentProxy")?;
        Ok(proxy)
    }

    /// Build an EditableTextProxy for the given address.
    async fn editable_text_proxy<'a>(
        &self,
        addr: &'a AtspiAddress,
    ) -> anyhow::Result<EditableTextProxy<'a>> {
        let conn = self.zbus_conn()?;
        let proxy = EditableTextProxy::builder(conn)
            .destination(addr.bus_name.as_str())?
            .path(addr.object_path.as_str())?
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .context("Failed to build EditableTextProxy")?;
        Ok(proxy)
    }

    /// Build a ValueProxy for the given address.
    async fn value_proxy<'a>(&self, addr: &'a AtspiAddress) -> anyhow::Result<ValueProxy<'a>> {
        let conn = self.zbus_conn()?;
        let proxy = ValueProxy::builder(conn)
            .destination(addr.bus_name.as_str())?
            .path(addr.object_path.as_str())?
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .context("Failed to build ValueProxy")?;
        Ok(proxy)
    }

    /// Build an ApplicationProxy for the given address (used for PID lookup).
    async fn application_proxy<'a>(
        &self,
        addr: &'a AtspiAddress,
    ) -> anyhow::Result<atspi::proxy::application::ApplicationProxy<'a>> {
        let conn = self.zbus_conn()?;
        let proxy = atspi::proxy::application::ApplicationProxy::builder(conn)
            .destination(addr.bus_name.as_str())?
            .path(addr.object_path.as_str())?
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .context("Failed to build ApplicationProxy")?;
        Ok(proxy)
    }

    /// Recursively capture the accessibility tree starting from an address.
    ///
    /// Returns a `BoxFuture` rather than `async fn` because the function calls
    /// itself recursively for child nodes, and Rust requires explicit boxing
    /// to give the resulting future a known size (E0733).
    fn capture_node<'a>(
        &'a self,
        addr: &'a AtspiAddress,
        current_depth: u32,
        max_depth: Option<u32>,
        include_hidden: bool,
    ) -> futures::future::BoxFuture<'a, anyhow::Result<Option<UnifiedNode>>> {
        Box::pin(async move {
            // Depth limit check.
            if let Some(max) = max_depth {
                if current_depth > max {
                    return Ok(None);
                }
            }

            let proxy = match self.accessible_proxy(addr).await {
                Ok(p) => p,
                Err(e) => {
                    trace!("Skipping inaccessible node {}: {e}", addr.object_path);
                    return Ok(None);
                }
            };

            // Fetch properties concurrently where possible.
            let name = proxy.name().await.unwrap_or_default();
            let description = proxy.description().await.ok().filter(|d| !d.is_empty());
            let role = proxy.get_role().await.unwrap_or(Role::Invalid);
            let state_set = proxy.get_state().await.unwrap_or_default();
            let interfaces = proxy
                .get_interfaces()
                .await
                .unwrap_or_else(|_| InterfaceSet::empty());

            // Convert AT-SPI states.
            let is_hidden = is_hidden(role, &state_set);

            // Skip hidden nodes unless requested.
            if is_hidden && !include_hidden {
                return Ok(None);
            }

            let unified_role = map_atspi_role(role);
            let state = convert_atspi_state(&state_set);

            // Fetch bounds via Component interface (if available).
            let bounds = if interfaces.contains(Interface::Component) {
                match self.component_proxy(addr).await {
                    Ok(comp) => match comp.get_extents(CoordType::Screen).await {
                        Ok((x, y, w, h)) => Some(UnifiedBounds {
                            x,
                            y,
                            width: w,
                            height: h,
                        }),
                        Err(_) => None,
                    },
                    Err(_) => None,
                }
            } else {
                None
            };

            // Determine supported interaction patterns from interfaces.
            let supported_patterns = determine_patterns(&interfaces);
            let is_interactive =
                unified_role.is_interactive_role() || !supported_patterns.is_empty();

            // Register handle for this element.
            let handle = self.register_handle(addr.clone()).await;

            // Recurse into children.
            let children_addrs = match proxy.get_children().await {
                Ok(children) => children,
                Err(e) => {
                    trace!("Could not get children for {}: {e}", addr.object_path);
                    vec![]
                }
            };

            let mut children_nodes = Vec::new();
            for child_obj_ref in &children_addrs {
                let child_addr = AtspiAddress {
                    bus_name: child_obj_ref.name.to_string(),
                    object_path: child_obj_ref.path.to_string(),
                };
                match self
                    .capture_node(&child_addr, current_depth + 1, max_depth, include_hidden)
                    .await
                {
                    Ok(Some(node)) => children_nodes.push(node),
                    Ok(None) => {} // hidden or depth-limited
                    Err(e) => {
                        trace!("Error capturing child {}: {e}", child_addr.object_path);
                    }
                }
            }

            let node = UnifiedNode {
                ref_id: self.alloc_ref(),
                role: unified_role,
                name: if name.is_empty() { None } else { Some(name) },
                value: None,
                description,
                bounds,
                state,
                is_interactive,
                level: None,
                automation_id: None,
                class_name: None,
                html_tag: None,
                url: None,
                source: NodeSource::Atspi,
                platform_handle: Some(handle),

                supported_patterns,
                generation: 0,
                children: children_nodes,
            };

            Ok(Some(node))
        })
    }

    /// Find a child application on the desktop by window title (partial, case-insensitive).
    async fn find_by_title(
        &self,
        desktop_proxy: &AccessibleProxy<'_>,
        title: &str,
    ) -> anyhow::Result<AtspiAddress> {
        let title_lower = title.to_lowercase();
        let children = desktop_proxy
            .get_children()
            .await
            .context("Failed to enumerate desktop children")?;

        for child_ref in &children {
            let child_addr = AtspiAddress {
                bus_name: child_ref.name.to_string(),
                object_path: child_ref.path.to_string(),
            };
            if let Ok(proxy) = self.accessible_proxy(&child_addr).await {
                // Check the application itself.
                if let Ok(name) = proxy.name().await {
                    if name.to_lowercase().contains(&title_lower) {
                        return Ok(child_addr);
                    }
                }
                // Also check the application's child windows.
                if let Ok(app_children) = proxy.get_children().await {
                    for win_ref in &app_children {
                        let win_addr = AtspiAddress {
                            bus_name: win_ref.name.to_string(),
                            object_path: win_ref.path.to_string(),
                        };
                        if let Ok(win_proxy) = self.accessible_proxy(&win_addr).await {
                            if let Ok(win_name) = win_proxy.name().await {
                                if win_name.to_lowercase().contains(&title_lower) {
                                    return Ok(child_addr);
                                }
                            }
                        }
                    }
                }
            }
        }

        bail!("No application found with title containing \"{title}\"")
    }

    /// Find a child application on the desktop by process ID.
    async fn find_by_pid(
        &self,
        desktop_proxy: &AccessibleProxy<'_>,
        pid: u32,
    ) -> anyhow::Result<AtspiAddress> {
        let children = desktop_proxy
            .get_children()
            .await
            .context("Failed to enumerate desktop children")?;

        for child_ref in &children {
            let child_addr = AtspiAddress {
                bus_name: child_ref.name.to_string(),
                object_path: child_ref.path.to_string(),
            };
            if let Ok(_proxy) = self.accessible_proxy(&child_addr).await {
                // AT-SPI applications expose get_id() or we can check the Application interface.
                // The accessible application proxy has a method to get the PID.
                if let Ok(app) = self.application_proxy(&child_addr).await {
                    // The `id` property on Application interface is the PID.
                    if let Ok(app_id) = app.id().await {
                        if app_id as u32 == pid {
                            return Ok(child_addr);
                        }
                    }
                }
            }
        }

        bail!("No application found with PID {pid}")
    }
}

#[async_trait]
impl PlatformAdapter for AtspiAdapter {
    fn backend_name(&self) -> &'static str {
        "atspi"
    }

    async fn connect(&mut self, target: ConnectionTarget, timeout_ms: u64) -> anyhow::Result<()> {
        let timeout = std::time::Duration::from_millis(timeout_ms);

        // A listener from a previous connection must not outlive it; its
        // registrations are deregistered over that (still held) connection.
        self.stop_event_listener().await;

        // Connect to the AT-SPI accessibility bus with a timeout.
        let conn = tokio::time::timeout(timeout, AccessibilityConnection::new())
            .await
            .context("Timed out connecting to AT-SPI bus")?
            .context("Failed to connect to AT-SPI accessibility bus")?;

        self.connection = Some(conn);

        // Get the desktop root (registry).
        let registry_addr = AtspiAddress {
            bus_name: "org.a11y.atspi.Registry".to_string(),
            object_path: "/org/a11y/atspi/accessible/root".to_string(),
        };

        let desktop_proxy = self
            .accessible_proxy(&registry_addr)
            .await
            .context("Failed to access AT-SPI registry root")?;

        let root_addr = match target {
            ConnectionTarget::Desktop => registry_addr,
            ConnectionTarget::WindowTitle(ref title) => {
                self.find_by_title(&desktop_proxy, title).await?
            }
            ConnectionTarget::ProcessId(pid) => self.find_by_pid(&desktop_proxy, pid).await?,
        };

        debug!(
            "AT-SPI connected to {} ({})",
            root_addr.bus_name, root_addr.object_path
        );

        self.root_address = Some(root_addr);
        self.connected.store(true, Ordering::Release);

        // Reset handles and the ref counter for a fresh session.
        self.handle_table.write().await.clear();
        self.next_ref.store(1, Ordering::Relaxed);

        Ok(())
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        self.stop_event_listener().await;
        self.connected.store(false, Ordering::Release);
        self.root_address = None;
        self.handle_table.write().await.clear();
        self.connection = None;
        debug!("AT-SPI adapter disconnected");
        Ok(())
    }

    fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    async fn capture_tree(
        &self,
        max_depth: Option<u32>,
        include_hidden: bool,
    ) -> anyhow::Result<UnifiedNode> {
        let root_addr = self
            .root_address
            .as_ref()
            .context("Not connected — call connect() first")?
            .clone();

        // What an element does not answer is left empty below. For the root
        // that would make an application that is gone look like an empty one.
        let root = self.accessible_proxy(&root_addr).await?;
        check_root_exists(&root.get_role().await, &root.get_state().await)?;

        // Old handles must not act on a changed tree, and would pile up.
        self.handle_table.write().await.clear();

        let node = self
            .capture_node(&root_addr, 0, max_depth, include_hidden)
            .await?
            .context("Root node was hidden or inaccessible")?;

        Ok(node)
    }

    /// Idempotent per connection: the previous listener (its match rules and
    /// its registry registrations) is stopped first. The match rules are
    /// registered before this returns, so a bus refusal is an `Err`, not a
    /// silently empty stream — and before any registry event is registered,
    /// so that `Err` leaves nothing registered. The whole call runs under
    /// `subscribe_lock`; if it is cancelled mid-registration, the partial
    /// registrations deregister from `Drop` still holding that lock.
    ///
    /// A match rule only filters what reaches this client; whether a GTK / Qt
    /// bridge emits an event at all depends on some client having registered
    /// for it with the registry (`org.a11y.atspi.Registry.RegisterEvent`).
    /// With no screen reader running, nothing else has, so the listener
    /// registers [`REGISTRY_EVENTS`] itself and deregisters them when it stops.
    async fn subscribe_events(&self) -> anyhow::Result<Option<mpsc::Receiver<A11yEvent>>> {
        use futures::StreamExt;

        let conn = self
            .connection
            .as_ref()
            .context("Not connected to AT-SPI bus")?;
        let zconn = conn.connection().clone();

        let guard = self.subscribe_lock.clone().lock_owned().await;
        let guard = self.stop_event_listener_locked(guard).await;

        // One stream per AT-SPI event match rule: focus changes, state changes
        // and structural (children) mutations. `for_match_rule` registers the
        // rule with the bus now, and removes it when the stream is dropped.
        const RULES: [&str; 3] = [
            "type='signal',interface='org.a11y.atspi.Event.Focus'",
            "type='signal',interface='org.a11y.atspi.Event.Object',member='StateChanged'",
            "type='signal',interface='org.a11y.atspi.Event.Object',member='ChildrenChanged'",
        ];
        let mut streams = Vec::with_capacity(RULES.len());
        for rule in RULES {
            let stream = zbus::MessageStream::for_match_rule(rule, &zconn, None)
                .await
                .with_context(|| format!("Failed to add AT-SPI match rule {rule}"))?;
            streams.push(stream);
        }
        let mut stream = futures::stream::select_all(streams);

        // Only now, with every match rule in place, ask the bridges to emit.
        // Nothing fallible follows, so there is no error path that would
        // have to await their deregistration.
        // `AccessibilityConnection` derefs to the registry proxy.
        let registry: Arc<dyn RegistrySink> = Arc::new(RegistryProxy::clone(conn));
        let mut registrations =
            RegistryRegistrations::register(registry, self.subscribe_lock.clone(), guard).await;
        let guard = registrations.release_guard();

        let (tx, rx) = mpsc::channel::<A11yEvent>(256);

        let listener = tokio::spawn(async move {
            let mut focus_dedupe = FocusDedupe::default();
            while let Some(msg) = stream.next().await {
                // zbus 4 yields `Result<Message, Error>` from MessageStream rather
                // than the bare `Arc<Message>` of zbus 3. Drop transient errors and
                // continue listening.
                let msg = match msg {
                    Ok(m) => m,
                    Err(e) => {
                        warn!("AT-SPI message stream error: {e}");
                        continue;
                    }
                };
                // Taken at receipt: the dedupe window measures how close
                // together the bus delivered two signals, not how long the
                // previous `send` waited on a full channel.
                let received = std::time::Instant::now();
                let header = msg.header();
                let sender = header
                    .sender()
                    .map(|s| s.as_str().to_string())
                    .unwrap_or_default();
                let interface = header.interface().map(|i| i.as_str().to_string());
                let member = header.member().map(|m| m.as_str().to_string());
                let path = header
                    .path()
                    .map(|p| p.as_str().to_string())
                    .unwrap_or_default();
                // Only a state change's detail decides its mapping; skip
                // decoding every other body.
                let detail = if member.as_deref() == Some("StateChanged") {
                    event_detail(&msg)
                } else {
                    None
                };

                let event = map_atspi_signal(
                    interface.as_deref(),
                    member.as_deref(),
                    path,
                    detail
                        .as_ref()
                        .map(|(kind, detail1)| (kind.as_str(), *detail1)),
                );

                if let Some(evt) = event {
                    if let A11yEvent::FocusChanged { ref_id, .. } = &evt {
                        if !focus_dedupe.admit(&sender, ref_id, received) {
                            trace!("AT-SPI duplicate focus for {sender} {ref_id} dropped");
                            continue;
                        }
                    }
                    if tx.send(evt).await.is_err() {
                        debug!("AT-SPI event receiver dropped, stopping event loop");
                        break;
                    }
                }
            }
        });

        self.install_event_listener(EventListener {
            task: listener,
            registrations,
        });
        drop(guard);

        Ok(Some(rx))
    }

    async fn interact(
        &self,
        platform_handle: u64,
        pattern: InteractionPattern,
        params: InteractionParams,
    ) -> anyhow::Result<InteractionResult> {
        let addr = self.lookup_handle(platform_handle).await?;

        match pattern {
            InteractionPattern::Invoke => match self.action_proxy(&addr).await {
                Ok(action) => match action.do_action(0).await {
                    Ok(success) => {
                        if success {
                            Ok(InteractionResult::ok(pattern))
                        } else {
                            Ok(InteractionResult::err(
                                pattern,
                                "AT-SPI action returned false",
                            ))
                        }
                    }
                    Err(e) => Ok(InteractionResult::err(
                        pattern,
                        format!("AT-SPI do_action failed: {e}"),
                    )),
                },
                Err(e) => Ok(InteractionResult::err(
                    pattern,
                    format!("Failed to create ActionProxy: {e}"),
                )),
            },

            InteractionPattern::Value => {
                let text = match &params {
                    InteractionParams::Text { value, .. } => value.clone(),
                    _ => bail!("Value pattern requires Text params"),
                };

                match self.editable_text_proxy(&addr).await {
                    Ok(et) => match et.set_text_contents(&text).await {
                        Ok(_) => Ok(InteractionResult::ok(pattern)),
                        Err(e) => Ok(InteractionResult::err(
                            pattern,
                            format!("set_text_contents failed: {e}"),
                        )),
                    },
                    Err(e) => Ok(InteractionResult::err(
                        pattern,
                        format!("Failed to create EditableTextProxy: {e}"),
                    )),
                }
            }

            InteractionPattern::RangeValue => {
                let val = match &params {
                    InteractionParams::RangeValue { value } => *value,
                    _ => bail!("RangeValue pattern requires RangeValue params"),
                };

                match self.value_proxy(&addr).await {
                    Ok(vp) => match vp.set_current_value(val).await {
                        Ok(_) => Ok(InteractionResult::ok(pattern)),
                        Err(e) => Ok(InteractionResult::err(
                            pattern,
                            format!("set_current_value failed: {e}"),
                        )),
                    },
                    Err(e) => Ok(InteractionResult::err(
                        pattern,
                        format!("Failed to create ValueProxy: {e}"),
                    )),
                }
            }

            InteractionPattern::Toggle => {
                // Toggle is implemented as a click/invoke action in AT-SPI.
                match self.action_proxy(&addr).await {
                    Ok(action) => match action.do_action(0).await {
                        Ok(_) => Ok(InteractionResult::ok(pattern)),
                        Err(e) => Ok(InteractionResult::err(
                            pattern,
                            format!("Toggle via do_action failed: {e}"),
                        )),
                    },
                    Err(e) => Ok(InteractionResult::err(
                        pattern,
                        format!("Failed to create ActionProxy for toggle: {e}"),
                    )),
                }
            }

            InteractionPattern::CoordinateClick => {
                // Return the center of the element's bounding box for fallback clicking.
                match self.component_proxy(&addr).await {
                    Ok(comp) => match comp.get_extents(CoordType::Screen).await {
                        Ok((x, y, w, h)) => {
                            let cx = x + w / 2;
                            let cy = y + h / 2;
                            debug!("CoordinateClick target: ({cx}, {cy})");
                            Ok(InteractionResult::ok(pattern))
                        }
                        Err(e) => Ok(InteractionResult::err(
                            pattern,
                            format!("get_extents failed: {e}"),
                        )),
                    },
                    Err(e) => Ok(InteractionResult::err(
                        pattern,
                        format!("Failed to create ComponentProxy: {e}"),
                    )),
                }
            }

            InteractionPattern::Selection => {
                // Selection via Action interface (select action, usually index 0 or 1).
                match self.action_proxy(&addr).await {
                    Ok(action) => {
                        // Try to find a "select" action by name.
                        let n_actions = action.nactions().await.unwrap_or(0);
                        let mut select_idx: Option<i32> = None;
                        for i in 0..n_actions {
                            if let Ok(name) = action.get_name(i).await {
                                if name.to_lowercase().contains("select") {
                                    select_idx = Some(i);
                                    break;
                                }
                            }
                        }
                        let idx = select_idx.unwrap_or(0);
                        match action.do_action(idx).await {
                            Ok(_) => Ok(InteractionResult::ok(pattern)),
                            Err(e) => Ok(InteractionResult::err(
                                pattern,
                                format!("Selection do_action({idx}) failed: {e}"),
                            )),
                        }
                    }
                    Err(e) => Ok(InteractionResult::err(
                        pattern,
                        format!("Failed to create ActionProxy for selection: {e}"),
                    )),
                }
            }

            InteractionPattern::ExpandCollapse => {
                // Expand/collapse via Action interface.
                match self.action_proxy(&addr).await {
                    Ok(action) => match action.do_action(0).await {
                        Ok(_) => Ok(InteractionResult::ok(pattern)),
                        Err(e) => Ok(InteractionResult::err(
                            pattern,
                            format!("ExpandCollapse do_action failed: {e}"),
                        )),
                    },
                    Err(e) => Ok(InteractionResult::err(
                        pattern,
                        format!("Failed to create ActionProxy for expand/collapse: {e}"),
                    )),
                }
            }

            InteractionPattern::Scroll => {
                // AT-SPI doesn't have a dedicated scroll interface; use Action "scroll".
                match self.action_proxy(&addr).await {
                    Ok(action) => {
                        let n_actions = action.nactions().await.unwrap_or(0);
                        let mut scroll_idx: Option<i32> = None;
                        for i in 0..n_actions {
                            if let Ok(name) = action.get_name(i).await {
                                if name.to_lowercase().contains("scroll") {
                                    scroll_idx = Some(i);
                                    break;
                                }
                            }
                        }
                        match scroll_idx {
                            Some(idx) => match action.do_action(idx).await {
                                Ok(_) => Ok(InteractionResult::ok(pattern)),
                                Err(e) => Ok(InteractionResult::err(
                                    pattern,
                                    format!("Scroll do_action failed: {e}"),
                                )),
                            },
                            None => Ok(InteractionResult::err(
                                pattern,
                                "No scroll action available on this element",
                            )),
                        }
                    }
                    Err(e) => Ok(InteractionResult::err(
                        pattern,
                        format!("Failed to create ActionProxy for scroll: {e}"),
                    )),
                }
            }

            InteractionPattern::Text => Ok(InteractionResult::err(
                pattern,
                format!("{pattern:?} is not supported by the AT-SPI adapter"),
            )),
        }
    }

    async fn supported_patterns(&self, platform_handle: u64) -> Vec<InteractionPattern> {
        let addr = match self.lookup_handle(platform_handle).await {
            Ok(a) => a,
            Err(_) => return vec![],
        };

        let proxy = match self.accessible_proxy(&addr).await {
            Ok(p) => p,
            Err(_) => return vec![],
        };

        let interfaces = match proxy.get_interfaces().await {
            Ok(i) => i,
            Err(_) => return vec![],
        };

        determine_patterns(&interfaces)
    }
}

// ---------------------------------------------------------------------------
// Helper functions
// ---------------------------------------------------------------------------

/// The `(kind, detail1)` of an AT-SPI event body — e.g. `("focused", 1)` for
/// `object:state-changed:focused` turning on.
///
/// Only the two leading fields are read. The body is decoded as a structure
/// of whatever signature it carries, so the trailing fields may be anything:
/// GTK and most toolkits send `siiva{sv}`, Qt sends `siiv(so)`, and the typed
/// `EventBodyOwned` of atspi 0.22 additionally requires the properties dict
/// to be keyed by unique bus names — a body that breaks that would lose its
/// focus event. `None` when the body does not start with a string and an
/// `i32`.
fn event_detail(msg: &zbus::Message) -> Option<(String, i32)> {
    let body = msg.body();
    let fields: zbus::zvariant::Structure<'_> = body.deserialize().ok()?;
    leading_kind_and_detail1(fields.fields())
}

/// `(kind, detail1)` from an event body's fields, ignoring everything after
/// the second. Pure, so it is tested without a message.
fn leading_kind_and_detail1(fields: &[zbus::zvariant::Value<'_>]) -> Option<(String, i32)> {
    use zbus::zvariant::Value;

    match fields {
        [Value::Str(kind), Value::I32(detail1), ..] => Some((kind.as_str().to_owned(), *detail1)),
        _ => None,
    }
}

/// How close together two `FocusChanged` for one element must be to count as
/// one focus change. A bridge that emits both the legacy `Focus:Focus` signal
/// and `object:state-changed:focused` reports a single change twice, back to
/// back.
const FOCUS_DEDUPE_WINDOW: std::time::Duration = std::time::Duration::from_millis(50);

/// Drops a `FocusChanged` that repeats the previous one's element within
/// [`FOCUS_DEDUPE_WINDOW`]. An element is its emitting bus name AND object
/// path: two applications can expose the same path (every application's
/// root is `/org/a11y/atspi/accessible/root`), so a path alone would merge a
/// real focus move between them. Pure (the clock is passed in), so it is
/// tested without a bus.
#[derive(Debug, Default)]
struct FocusDedupe {
    /// The last `FocusChanged` admitted: its sender, element path and when.
    last: Option<(String, String, std::time::Instant)>,
}

impl FocusDedupe {
    /// Whether a `FocusChanged` from `sender` for `path`, received at `now`,
    /// should be forwarded. The window runs from the last ADMITTED event, so
    /// a steady repeat is still forwarded once per window rather than
    /// suppressed forever.
    fn admit(&mut self, sender: &str, path: &str, now: std::time::Instant) -> bool {
        if let Some((last_sender, last_path, at)) = &self.last {
            if last_sender == sender
                && last_path == path
                && now.saturating_duration_since(*at) < FOCUS_DEDUPE_WINDOW
            {
                return false;
            }
        }
        self.last = Some((sender.to_owned(), path.to_owned(), now));
        true
    }
}

/// Map one AT-SPI signal to an [`A11yEvent`]. Pure, so the mapping is tested
/// without a bus.
///
/// `path` is the emitting object's D-Bus path (carried as the event's ref:
/// it is not a ref-manager ref, and consumers resolve it themselves).
/// `detail` is the state-change body's `(kind, detail1)`, when decoded.
///
/// Focus arrives two ways. Modern bridges emit `Event.Object:StateChanged`
/// with kind `focused` and `detail1 == 1`; some also still emit the legacy
/// `Event.Focus:Focus` signal (the listener collapses the resulting pair, see
/// [`FocusDedupe`]). Both become `FocusChanged`. A `focused`
/// state turning OFF (`detail1 == 0`) is the old element losing focus; the
/// gaining element sends its own `focused`/1, so that one stays an ordinary
/// state `PropertyChanged`.
fn map_atspi_signal(
    interface: Option<&str>,
    member: Option<&str>,
    path: String,
    detail: Option<(&str, i32)>,
) -> Option<A11yEvent> {
    match (interface, member) {
        (Some("org.a11y.atspi.Event.Focus"), _) => Some(A11yEvent::FocusChanged {
            ref_id: path,
            node_name: None,
        }),
        (Some("org.a11y.atspi.Event.Object"), Some("StateChanged")) => match detail {
            Some(("focused", 1)) => Some(A11yEvent::FocusChanged {
                ref_id: path,
                node_name: None,
            }),
            _ => Some(A11yEvent::PropertyChanged {
                ref_id: path,
                property: "state".to_string(),
                old_value: None,
                new_value: None,
            }),
        },
        (Some("org.a11y.atspi.Event.Object"), Some("ChildrenChanged")) => {
            Some(A11yEvent::StructureChanged {
                parent_ref: path,
                change_type: StructureChangeType::Subtree,
            })
        }
        _ => None,
    }
}

/// Map AT-SPI `Role` enum to `UnifiedRole`.
fn map_atspi_role(role: Role) -> UnifiedRole {
    match role {
        Role::PushButton => UnifiedRole::Button,
        Role::CheckBox => UnifiedRole::Checkbox,
        Role::ComboBox => UnifiedRole::Combobox,
        Role::Dialog => UnifiedRole::Dialog,
        Role::Text => UnifiedRole::StaticText,
        Role::Entry => UnifiedRole::Textbox,
        Role::Menu => UnifiedRole::Menu,
        Role::MenuBar => UnifiedRole::Menubar,
        Role::MenuItem => UnifiedRole::Menuitem,
        Role::CheckMenuItem => UnifiedRole::Menuitemcheckbox,
        Role::RadioMenuItem => UnifiedRole::Menuitemradio,
        Role::PageTab => UnifiedRole::Tab,
        Role::PageTabList => UnifiedRole::Tablist,
        Role::Tree => UnifiedRole::Tree,
        Role::TreeItem => UnifiedRole::Treeitem,
        Role::TreeTable => UnifiedRole::Treegrid,
        Role::Table => UnifiedRole::Table,
        Role::TableCell => UnifiedRole::Cell,
        Role::TableColumnHeader => UnifiedRole::Columnheader,
        Role::TableRowHeader => UnifiedRole::Rowheader,
        Role::TableRow => UnifiedRole::Row,
        Role::List => UnifiedRole::List,
        Role::ListItem => UnifiedRole::Listitem,
        Role::Slider => UnifiedRole::Slider,
        Role::SpinButton => UnifiedRole::Spinbutton,
        Role::Link => UnifiedRole::Link,
        Role::Heading => UnifiedRole::Heading,
        Role::Panel => UnifiedRole::Pane,
        Role::Frame => UnifiedRole::Window,
        Role::ScrollBar => UnifiedRole::Scrollbar,
        Role::Separator => UnifiedRole::Separator,
        Role::ToolBar => UnifiedRole::Toolbar,
        Role::ToolTip => UnifiedRole::Tooltip,
        Role::ProgressBar => UnifiedRole::Progressbar,
        Role::RadioButton => UnifiedRole::Radio,
        Role::Label => UnifiedRole::StaticText,
        Role::Image => UnifiedRole::Img,
        Role::DocumentFrame => UnifiedRole::Document,
        Role::DocumentWeb => UnifiedRole::Document,
        Role::Application => UnifiedRole::Application,
        Role::StatusBar => UnifiedRole::Status,
        Role::Filler => UnifiedRole::Group,
        Role::Form => UnifiedRole::Form,
        Role::Paragraph => UnifiedRole::Paragraph,
        Role::Alert => UnifiedRole::Alert,
        Role::ListBox => UnifiedRole::Listbox,
        Role::ToggleButton => UnifiedRole::Button,
        Role::ScrollPane => UnifiedRole::Pane,
        Role::Viewport => UnifiedRole::Region,
        Role::PasswordText => UnifiedRole::Textbox,
        // NOTE: atspi 0.22 renamed these variants — `EditBar` → `Editbar`
        // (lowercase b) and `Glass` → `GlassPane`. The original mappings
        // (Edit / Pane) are preserved.
        Role::Editbar => UnifiedRole::Edit,
        Role::GlassPane => UnifiedRole::Pane,
        Role::Extended => UnifiedRole::Custom,
        _ => UnifiedRole::Unknown,
    }
}

/// Whether an element is not on the screen. The desktop and an application
/// have no visibility states at all, only their windows do. Reading that as
/// hidden would make every capture fail at its root.
fn is_hidden(role: Role, state_set: &atspi::StateSet) -> bool {
    if state_set.contains(State::Defunct) {
        return true;
    }
    !matches!(role, Role::Application | Role::DesktopFrame)
        && !state_set.contains(State::Showing)
        && !state_set.contains(State::Visible)
}

/// Fails if the root of a capture is gone, going by its answers to these two
/// requests. A toolkit that merely does not support one of them is no failure.
fn check_root_exists(
    role: &zbus::Result<Role>,
    states: &zbus::Result<atspi::StateSet>,
) -> anyhow::Result<()> {
    if matches!(states, Ok(states) if states.contains(State::Defunct)) {
        bail!("Root element is gone");
    }
    for error in [role.as_ref().err(), states.as_ref().err()] {
        if let Some(error) = error.filter(|error| is_peer_gone(error)) {
            bail!("Root element is gone: {error}");
        }
    }
    Ok(())
}

/// Whether a request failed because the application or the object no longer
/// exists, or because no reply came.
fn is_peer_gone(error: &zbus::Error) -> bool {
    use zbus::fdo;
    let error = match error {
        zbus::Error::FDO(error) => (**error).clone(),
        // Turns the error name of a reply into the variant.
        error => fdo::Error::from(error.clone()),
    };
    matches!(
        error,
        fdo::Error::ServiceUnknown(_)
            | fdo::Error::NameHasNoOwner(_)
            | fdo::Error::UnknownObject(_)
            | fdo::Error::NoReply(_)
            | fdo::Error::Timeout(_)
            | fdo::Error::TimedOut(_)
            | fdo::Error::Disconnected(_)
            | fdo::Error::ZBus(zbus::Error::InputOutput(_))
    )
}

/// Convert AT-SPI `StateSet` flags to `UnifiedState`.
fn convert_atspi_state(state_set: &atspi::StateSet) -> UnifiedState {
    UnifiedState {
        is_focused: state_set.contains(State::Focused),
        is_disabled: !state_set.contains(State::Sensitive),
        is_hidden: !state_set.contains(State::Showing),
        is_expanded: if state_set.contains(State::Expandable) {
            TriBool::from_option(Some(state_set.contains(State::Expanded)))
        } else {
            TriBool::NotApplicable
        },
        is_selected: if state_set.contains(State::Selectable) {
            TriBool::from_option(Some(state_set.contains(State::Selected)))
        } else {
            TriBool::NotApplicable
        },
        is_checked: if state_set.contains(State::Checkable) {
            TriBool::from_option(Some(state_set.contains(State::Checked)))
        } else {
            TriBool::NotApplicable
        },
        is_pressed: if state_set.contains(State::Pressed) {
            TriBool::True
        } else {
            TriBool::NotApplicable
        },
        is_readonly: !state_set.contains(State::Editable),
        is_required: state_set.contains(State::Required),
        is_multiselectable: state_set.contains(State::Multiselectable),
        is_editable: state_set.contains(State::Editable),
        is_focusable: state_set.contains(State::Focusable),
        is_modal: state_set.contains(State::Modal),
    }
}

/// Determine which interaction patterns are supported based on AT-SPI interfaces.
///
/// Takes `&InterfaceSet` (atspi's bitflag-based interface bag) rather than a slice.
/// `InterfaceSet::contains` accepts the `Interface` enum by value.
fn determine_patterns(interfaces: &InterfaceSet) -> Vec<InteractionPattern> {
    let mut patterns = Vec::new();

    if interfaces.contains(Interface::Action) {
        patterns.push(InteractionPattern::Invoke);
    }
    if interfaces.contains(Interface::EditableText) {
        patterns.push(InteractionPattern::Value);
    }
    if interfaces.contains(Interface::Value) {
        patterns.push(InteractionPattern::RangeValue);
    }
    if interfaces.contains(Interface::Selection) {
        patterns.push(InteractionPattern::Selection);
    }
    if interfaces.contains(Interface::Component) {
        patterns.push(InteractionPattern::CoordinateClick);
    }

    patterns
}

#[cfg(test)]
mod tests {
    use super::*;

    const OBJECT: Option<&str> = Some("org.a11y.atspi.Event.Object");
    const PATH: &str = "/org/a11y/atspi/accessible/42";

    fn focus_changed(event: Option<A11yEvent>) -> Option<(String, Option<String>)> {
        match event {
            Some(A11yEvent::FocusChanged { ref_id, node_name }) => Some((ref_id, node_name)),
            _ => None,
        }
    }

    #[tokio::test]
    async fn a_handle_of_an_earlier_connection_finds_nothing() {
        let mut adapter = AtspiAdapter::new();
        let address = |path: &str| AtspiAddress {
            bus_name: ":1.1".to_string(),
            object_path: path.to_string(),
        };
        let cancel = adapter.register_handle(address("/cancel")).await;
        assert!(adapter.lookup_handle(cancel).await.is_ok());
        adapter.disconnect().await.unwrap();

        let delete = AtspiAdapter::new();
        for adapter in [&adapter, &delete] {
            assert_ne!(adapter.register_handle(address("/delete")).await, cancel);
            assert!(adapter.lookup_handle(cancel).await.is_err());
        }
    }

    #[test]
    fn a_desktop_or_application_without_states_is_not_hidden() {
        let none = atspi::StateSet::empty();
        assert!(!is_hidden(Role::DesktopFrame, &none));
        assert!(!is_hidden(Role::Application, &none));
        assert!(is_hidden(Role::Frame, &none));
        assert!(!is_hidden(
            Role::Frame,
            &atspi::StateSet::new(State::Showing)
        ));
        assert!(is_hidden(
            Role::Application,
            &atspi::StateSet::new(State::Defunct)
        ));
    }

    /// The error zbus makes of an error reply with this name.
    fn error_reply(name: &str) -> zbus::Error {
        let call = zbus::Message::method("/", "GetRole")
            .unwrap()
            .build(&())
            .unwrap();
        let name = format!("org.freedesktop.DBus.Error.{name}");
        zbus::Message::method_error(&call, name)
            .unwrap()
            .build(&("details",))
            .unwrap()
            .into()
    }

    #[test]
    fn a_root_that_is_gone_is_an_error() {
        let role = || Ok(Role::Application);
        let states = || Ok(atspi::StateSet::empty());
        for name in [
            "ServiceUnknown",
            "NameHasNoOwner",
            "UnknownObject",
            "NoReply",
            "Disconnected",
        ] {
            let gone = || error_reply(name);
            assert!(
                check_root_exists(&Err(gone()), &states()).is_err(),
                "{name}"
            );
            assert!(check_root_exists(&role(), &Err(gone())).is_err(), "{name}");
        }
        let bus_is_gone = std::io::Error::from(std::io::ErrorKind::BrokenPipe);
        assert!(check_root_exists(&Err(bus_is_gone.into()), &states()).is_err());
        let defunct = Ok(atspi::StateSet::new(State::Defunct));
        assert!(check_root_exists(&role(), &defunct).is_err());
        let unsupported = Err(error_reply("UnknownMethod"));
        assert!(check_root_exists(&unsupported, &defunct).is_err());
    }

    #[test]
    fn a_root_that_does_not_support_role_or_state_is_captured() {
        for name in [
            "UnknownMethod",
            "UnknownInterface",
            "NotSupported",
            "Failed",
        ] {
            let role = Err(error_reply(name));
            let states = Err(error_reply(name));
            assert!(check_root_exists(&role, &states).is_ok(), "{name}");
        }
        let role = Ok(Role::Application);
        assert!(check_root_exists(&role, &Err(zbus::Error::InvalidReply)).is_ok());
        assert!(check_root_exists(&role, &Ok(atspi::StateSet::empty())).is_ok());
    }

    #[test]
    fn legacy_focus_signal_maps_to_focus_changed() {
        let ev = map_atspi_signal(
            Some("org.a11y.atspi.Event.Focus"),
            Some("Focus"),
            PATH.into(),
            None,
        );
        assert_eq!(focus_changed(ev), Some((PATH.to_string(), None)));
    }

    #[test]
    fn state_changed_focused_on_maps_to_focus_changed() {
        let ev = map_atspi_signal(
            OBJECT,
            Some("StateChanged"),
            PATH.into(),
            Some(("focused", 1)),
        );
        assert_eq!(focus_changed(ev), Some((PATH.to_string(), None)));
    }

    #[test]
    fn state_changed_focused_off_stays_a_property_change() {
        let ev = map_atspi_signal(
            OBJECT,
            Some("StateChanged"),
            PATH.into(),
            Some(("focused", 0)),
        );
        assert!(matches!(
            ev,
            Some(A11yEvent::PropertyChanged { ref ref_id, ref property, .. })
                if ref_id == PATH && property == "state"
        ));
    }

    #[test]
    fn other_state_changes_and_undecoded_bodies_stay_property_changes() {
        for detail in [Some(("checked", 1)), Some(("selected", 0)), None] {
            let ev = map_atspi_signal(OBJECT, Some("StateChanged"), PATH.into(), detail);
            assert!(
                matches!(ev, Some(A11yEvent::PropertyChanged { .. })),
                "{detail:?} -> {ev:?}"
            );
        }
    }

    #[test]
    fn children_changed_maps_to_structure_changed() {
        let ev = map_atspi_signal(OBJECT, Some("ChildrenChanged"), PATH.into(), None);
        assert!(matches!(
            ev,
            Some(A11yEvent::StructureChanged { ref parent_ref, .. }) if parent_ref == PATH
        ));
    }

    #[test]
    fn unrelated_signals_are_dropped() {
        assert!(map_atspi_signal(OBJECT, Some("BoundsChanged"), PATH.into(), None).is_none());
        assert!(map_atspi_signal(None, None, PATH.into(), None).is_none());
    }

    /// A stand-in listener: pending forever, holding a sender whose drop
    /// signals that the task was torn down (aborted and dropped).
    fn parked_listener() -> (
        tokio::task::JoinHandle<()>,
        tokio::sync::oneshot::Receiver<()>,
    ) {
        let (alive_tx, alive_rx) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            let _alive = alive_tx;
            std::future::pending::<()>().await;
        });
        (handle, alive_rx)
    }

    async fn torn_down(alive: tokio::sync::oneshot::Receiver<()>) -> bool {
        // The sender is only ever dropped, never sent on: Err == torn down.
        matches!(
            tokio::time::timeout(std::time::Duration::from_secs(2), alive).await,
            Ok(Err(_))
        )
    }

    fn busless(task: tokio::task::JoinHandle<()>) -> EventListener {
        EventListener {
            task,
            registrations: RegistryRegistrations::none(),
        }
    }

    #[tokio::test]
    async fn replacing_the_listener_tears_the_previous_one_down() {
        let adapter = AtspiAdapter::new();
        let (first, first_alive) = parked_listener();
        adapter.install_event_listener(busless(first));
        let (second, mut second_alive) = parked_listener();
        adapter.install_event_listener(busless(second));

        assert!(
            torn_down(first_alive).await,
            "displaced listener still running"
        );
        assert!(
            matches!(
                second_alive.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ),
            "the new listener must keep running"
        );
    }

    #[tokio::test]
    async fn disconnect_tears_the_listener_down_without_a_bus() {
        let mut adapter = AtspiAdapter::new();
        let (listener, alive) = parked_listener();
        adapter.install_event_listener(busless(listener));

        adapter.disconnect().await.unwrap();

        assert!(torn_down(alive).await, "listener outlived disconnect");
        assert!(adapter.event_listener.lock().unwrap().is_none());
    }

    /// A registry stand-in recording every call, in order, as
    /// `"register <event>"` / `"deregister <event>"`.
    #[derive(Default)]
    struct FakeSink {
        log: Mutex<Vec<String>>,
        refuse_register: bool,
        stall_register: bool,
        /// Deregistering this event never completes.
        stall_deregister: Option<&'static str>,
        /// Every deregistration waits for a permit here.
        gate: Option<Arc<tokio::sync::Semaphore>>,
    }

    impl FakeSink {
        fn record(&self, entry: String) {
            self.log.lock().unwrap().push(entry);
        }

        fn log(&self) -> Vec<String> {
            self.log.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl RegistrySink for FakeSink {
        async fn register_event(&self, event: &'static str) -> anyhow::Result<()> {
            self.record(format!("register {event}"));
            if self.stall_register {
                std::future::pending::<()>().await;
            }
            if self.refuse_register {
                bail!("refused");
            }
            Ok(())
        }

        async fn deregister_event(&self, event: &'static str) -> anyhow::Result<()> {
            self.record(format!("deregister {event}"));
            if self.stall_deregister == Some(event) {
                std::future::pending::<()>().await;
            }
            if let Some(gate) = &self.gate {
                gate.acquire().await.unwrap().forget();
            }
            Ok(())
        }
    }

    fn deregistered(events: &[&str]) -> Vec<String> {
        events.iter().map(|e| format!("deregister {e}")).collect()
    }

    /// All of [`REGISTRY_EVENTS`], registered with `sink`.
    fn registered(
        sink: &Arc<FakeSink>,
        lock: Option<SubscribeLock>,
        held: Option<SubscribeGuard>,
    ) -> RegistryRegistrations {
        RegistryRegistrations {
            sink: Some(sink.clone()),
            events: REGISTRY_EVENTS.to_vec(),
            lock,
            held,
        }
    }

    /// Poll `done` (yielding to the runtime) for up to 2 s of real time.
    async fn eventually(mut done: impl FnMut() -> bool) -> bool {
        for _ in 0..200 {
            if done() {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        done()
    }

    fn new_lock() -> SubscribeLock {
        Arc::new(tokio::sync::Mutex::new(()))
    }

    #[tokio::test]
    async fn register_records_every_event_and_hands_the_guard_back() {
        let sink = Arc::new(FakeSink::default());
        let lock = new_lock();
        let guard = lock.clone().lock_owned().await;
        let mut regs = RegistryRegistrations::register(sink.clone(), lock.clone(), guard).await;
        assert_eq!(regs.events, REGISTRY_EVENTS.to_vec());
        assert!(
            lock.try_lock().is_err(),
            "the guard is held through register"
        );
        drop(regs.release_guard());
        assert!(lock.try_lock().is_ok());
        regs.deregister().await;
    }

    #[tokio::test]
    async fn a_refused_registration_is_not_deregistered() {
        let sink = Arc::new(FakeSink {
            refuse_register: true,
            ..FakeSink::default()
        });
        let lock = new_lock();
        let guard = lock.clone().lock_owned().await;
        let regs = RegistryRegistrations::register(sink.clone(), lock, guard).await;
        assert!(regs.events.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_wedged_registry_cannot_hang_register_or_deregister() {
        let sink = Arc::new(FakeSink {
            stall_register: true,
            stall_deregister: Some(REGISTRY_EVENTS[1]),
            ..FakeSink::default()
        });
        let lock = new_lock();
        let guard = lock.clone().lock_owned().await;
        let started = tokio::time::Instant::now();
        let mut regs = RegistryRegistrations::register(sink.clone(), lock, guard).await;
        // A timed-out registration may still have landed: it is kept.
        assert_eq!(regs.events, REGISTRY_EVENTS.to_vec());
        assert_eq!(started.elapsed(), REGISTRY_CALL_TIMEOUT * 3);

        let started = tokio::time::Instant::now();
        regs.deregister().await;
        assert!(regs.events.is_empty());
        assert_eq!(started.elapsed(), REGISTRY_CALL_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_deregistration_leaves_the_rest_to_drop() {
        let [first, second, third] = REGISTRY_EVENTS;
        let sink = Arc::new(FakeSink {
            stall_deregister: Some(second),
            ..FakeSink::default()
        });
        let mut regs = registered(&sink, None, None);
        let cancelled = tokio::time::timeout(REGISTRY_CALL_TIMEOUT / 5, regs.deregister()).await;
        assert!(cancelled.is_err());
        // `third` completed and was popped; `second` was in flight.
        assert_eq!(regs.events, vec![first, second]);

        drop(regs);
        tokio::time::sleep(REGISTRY_CALL_TIMEOUT * 4).await;
        assert_eq!(sink.log(), deregistered(&[third, second, second, first]));
    }

    #[tokio::test]
    async fn a_dropped_set_deregisters_only_once_it_holds_the_lock() {
        let sink = Arc::new(FakeSink::default());
        let lock = new_lock();
        let subscribing = lock.clone().lock_owned().await;
        drop(registered(&sink, Some(lock.clone()), None));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            sink.log().is_empty(),
            "deregistered while the lock was held"
        );

        drop(subscribing);
        let mut expected = REGISTRY_EVENTS;
        expected.reverse();
        assert!(eventually(|| sink.log() == deregistered(&expected)).await);
    }

    /// The cancellation path: a set dropped while holding the guard keeps the
    /// lock until its deregistration finishes, so a retrying
    /// `subscribe_events` registers only after it.
    #[tokio::test]
    async fn a_dropped_set_holding_the_guard_keeps_the_lock_until_deregistered() {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let sink = Arc::new(FakeSink {
            gate: Some(gate.clone()),
            ..FakeSink::default()
        });
        let lock = new_lock();
        let guard = lock.clone().lock_owned().await;
        drop(registered(&sink, Some(lock.clone()), Some(guard)));

        let retry = tokio::spawn({
            let (lock, sink) = (lock.clone(), sink.clone());
            async move {
                let _serialized = lock.lock_owned().await;
                sink.record("register (retry)".to_string());
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            lock.try_lock().is_err(),
            "lock released before deregistering"
        );

        gate.add_permits(REGISTRY_EVENTS.len());
        tokio::time::timeout(std::time::Duration::from_secs(2), retry)
            .await
            .expect("the retry never got the lock")
            .unwrap();
        let mut expected = REGISTRY_EVENTS;
        expected.reverse();
        let mut want = deregistered(&expected);
        want.push("register (retry)".to_string());
        assert_eq!(sink.log(), want);
    }

    #[tokio::test]
    async fn dropping_the_adapter_in_a_runtime_deregisters_its_events() {
        let adapter = AtspiAdapter::new();
        let sink = Arc::new(FakeSink::default());
        let (listener, alive) = parked_listener();
        adapter.install_event_listener(EventListener {
            task: listener,
            registrations: registered(&sink, Some(adapter.subscribe_lock.clone()), None),
        });

        drop(adapter);

        assert!(torn_down(alive).await, "listener outlived the adapter");
        assert!(eventually(|| sink.log().len() == REGISTRY_EVENTS.len()).await);
    }

    #[test]
    fn dropping_the_adapter_outside_a_runtime_warns_instead_of_deregistering() {
        let adapter = AtspiAdapter::new();
        let sink = Arc::new(FakeSink::default());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (listener, _alive) = rt.block_on(async { parked_listener() });
        adapter.install_event_listener(EventListener {
            task: listener,
            registrations: registered(&sink, Some(adapter.subscribe_lock.clone()), None),
        });

        // Outside `block_on` there is no current runtime to spawn on.
        drop(adapter);

        assert!(sink.log().is_empty());
    }

    #[test]
    fn registry_events_are_narrow_and_in_libatspi_form() {
        for event in REGISTRY_EVENTS {
            assert_eq!(event, event.to_lowercase(), "{event}");
            assert!(event.contains(':'), "{event}");
        }
        assert!(
            !REGISTRY_EVENTS.contains(&"object:") && !REGISTRY_EVENTS.contains(&"Object:"),
            "a whole-class registration makes every bridge emit every object event"
        );
    }

    /// A real `StateChanged` signal, built offline (no connection).
    fn state_changed_message<B>(body: &B) -> zbus::Message
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        zbus::Message::signal(PATH, "org.a11y.atspi.Event.Object", "StateChanged")
            .unwrap()
            .build(body)
            .unwrap()
    }

    #[test]
    fn event_detail_decodes_a_standard_state_changed_body() {
        use zbus::zvariant::Value;
        let props: HashMap<String, Value<'_>> = HashMap::new();
        let msg = state_changed_message(&("focused", 1i32, 0i32, Value::from(0i32), props));
        assert_eq!(msg.body().signature().unwrap().as_str(), "siiva{sv}");
        assert_eq!(event_detail(&msg), Some(("focused".to_string(), 1)));
    }

    #[test]
    fn event_detail_tolerates_a_properties_dict_not_keyed_by_unique_names() {
        use zbus::zvariant::Value;
        let mut props: HashMap<String, Value<'_>> = HashMap::new();
        props.insert("not a unique name".to_string(), Value::from("x"));
        let msg = state_changed_message(&("focused", 1i32, 0i32, Value::from(0i32), props));
        // The typed body the crate offers refuses this one.
        assert!(msg
            .body()
            .deserialize::<atspi::events::EventBodyOwned>()
            .is_err());
        assert_eq!(event_detail(&msg), Some(("focused".to_string(), 1)));
    }

    #[test]
    fn event_detail_decodes_a_qt_state_changed_body() {
        use zbus::zvariant::{ObjectPath, Value};
        let msg = state_changed_message(&(
            "focused",
            1i32,
            0i32,
            Value::from(0i32),
            (":1.42", ObjectPath::try_from(PATH).unwrap()),
        ));
        assert_eq!(event_detail(&msg), Some(("focused".to_string(), 1)));
    }

    #[test]
    fn event_detail_is_none_for_a_body_without_the_leading_fields() {
        let msg = state_changed_message(&(7i32, "focused"));
        assert_eq!(event_detail(&msg), None);
    }

    #[test]
    fn focus_dedupe_drops_a_repeat_within_the_window_only() {
        let t0 = std::time::Instant::now();
        let ms = std::time::Duration::from_millis;
        let mut d = FocusDedupe::default();
        assert!(d.admit(":1.7", "/a", t0));
        assert!(
            !d.admit(":1.7", "/a", t0 + ms(10)),
            "same element, inside the window"
        );
        assert!(
            d.admit(":1.7", "/b", t0 + ms(20)),
            "a different element is a new focus"
        );
        assert!(
            d.admit(":1.7", "/a", t0 + ms(30)),
            "back to /a is a real change"
        );
        assert!(!d.admit(":1.7", "/a", t0 + ms(79)));
        assert!(
            d.admit(":1.7", "/a", t0 + ms(80)),
            "window runs from the last admitted"
        );
    }

    #[test]
    fn focus_dedupe_keys_on_the_sender_as_well_as_the_path() {
        let t0 = std::time::Instant::now();
        let ms = std::time::Duration::from_millis;
        let mut d = FocusDedupe::default();
        assert!(d.admit(":1.7", "/a", t0));
        assert!(
            d.admit(":1.9", "/a", t0 + ms(5)),
            "the same path in another application is a different element"
        );
        assert!(
            !d.admit(":1.9", "/a", t0 + ms(10)),
            "a repeat from that application is still collapsed"
        );
    }
}
