//! Platform adapter trait and shared types.
//!
//! Defines the contract that each platform-specific accessibility backend must
//! implement. The `PlatformAdapter` trait provides a uniform interface for
//! connecting, capturing trees, subscribing to events, and interacting with
//! elements across Windows UIA, Linux AT-SPI, and macOS AX.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use super::events::A11yEvent;
use super::model::{InteractionPattern, UnifiedNode};

/// Target specification for connecting to an accessibility source.
#[derive(Debug, Clone)]
pub enum ConnectionTarget {
    /// Match by window title (partial, case-insensitive).
    WindowTitle(String),
    /// Match by process ID.
    ProcessId(u32),
    /// Connect to the desktop root (all windows).
    Desktop,
}

impl ConnectionTarget {
    /// Read a target as users write it: `desktop`, `pid:1234`, or else a window
    /// title. The first two in any case.
    pub fn parse(target: &str) -> Result<Self, InvalidTarget> {
        let lower = target.to_lowercase();
        if lower == "desktop" {
            return Ok(Self::Desktop);
        }
        match lower.strip_prefix("pid:") {
            Some(pid) => pid
                .trim()
                .parse()
                .map(Self::ProcessId)
                .map_err(|_| InvalidTarget(pid.to_string())),
            None => Ok(Self::WindowTitle(target.to_string())),
        }
    }

    /// Whether both name the same source. Titles are matched without regard to
    /// case, so they are compared that way too.
    pub fn is_same_as(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Desktop, Self::Desktop) => true,
            (Self::ProcessId(a), Self::ProcessId(b)) => a == b,
            (Self::WindowTitle(a), Self::WindowTitle(b)) => a.to_lowercase() == b.to_lowercase(),
            _ => false,
        }
    }
}

impl std::fmt::Display for ConnectionTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WindowTitle(title) => write!(f, "window '{title}'"),
            Self::ProcessId(pid) => write!(f, "process {pid}"),
            Self::Desktop => write!(f, "the desktop"),
        }
    }
}

/// A `pid:` target whose process id is not a number.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Invalid PID: {0}")]
pub struct InvalidTarget(String);

/// Parameters for interaction commands.
#[derive(Debug, Clone)]
pub enum InteractionParams {
    /// No additional parameters (for Invoke, Toggle, CoordinateClick).
    None,
    /// Text input parameters (for Value).
    Text { value: String, clear_first: bool },
    /// Scroll direction (for Scroll).
    ScrollDirection { horizontal: i32, vertical: i32 },
    /// Numeric value (for RangeValue, e.g. slider position).
    RangeValue { value: f64 },
    /// Expand or collapse (for ExpandCollapse).
    ExpandCollapse { expand: bool },
}

/// Result of an interaction attempt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InteractionResult {
    /// Whether the interaction succeeded.
    pub success: bool,
    /// Error message if the interaction failed.
    pub error: Option<String>,
    /// Which pattern was actually used.
    pub pattern_used: InteractionPattern,
}

impl InteractionResult {
    pub fn ok(pattern: InteractionPattern) -> Self {
        Self {
            success: true,
            error: None,
            pattern_used: pattern,
        }
    }

    pub fn err(pattern: InteractionPattern, msg: impl Into<String>) -> Self {
        Self {
            success: false,
            error: Some(msg.into()),
            pattern_used: pattern,
        }
    }
}

/// Contract for platform-specific accessibility backends.
///
/// Each platform adapter (UIA, AT-SPI, AX) implements this trait.
/// The `AccessibilityManager` holds a `Box<dyn PlatformAdapter>` and
/// dispatches operations through it.
#[async_trait]
pub trait PlatformAdapter: Send + Sync {
    /// Human-readable backend name (e.g., `"uia"`, `"atspi"`, `"ax"`).
    fn backend_name(&self) -> &'static str;

    /// Connect to an accessibility source.
    async fn connect(&mut self, target: ConnectionTarget, timeout_ms: u64) -> anyhow::Result<()>;

    /// Disconnect and release resources.
    async fn disconnect(&mut self) -> anyhow::Result<()>;

    /// Whether currently connected to a source.
    fn is_connected(&self) -> bool;

    /// Capture the full accessibility tree.
    ///
    /// The adapter normalizes platform-native roles and states to `UnifiedRole`
    /// and `UnifiedState`. Platform element handles are stored in `platform_handle`
    /// for later interaction dispatch.
    async fn capture_tree(
        &self,
        max_depth: Option<u32>,
        include_hidden: bool,
    ) -> anyhow::Result<UnifiedNode>;

    /// Subscribe to accessibility events.
    ///
    /// Returns a channel receiver for events, or `None` if the platform does
    /// not support event streaming.
    ///
    /// # Contract
    ///
    /// * **Idempotent per connection.** `AccessibilityManager` calls this on
    ///   every `connect`, so a second call must release whatever the first one
    ///   registered (native handler, listener task, bus match rules) before
    ///   registering anew — at most one live registration per adapter.
    /// * **`disconnect` releases it**, as does a subsequent `connect`; the
    ///   receiver previously handed out then ends.
    /// * **Registration is awaited.** If the native registration fails, return
    ///   `Err` rather than a receiver that will never yield, so callers never
    ///   believe a dead stream is live.
    async fn subscribe_events(&self) -> anyhow::Result<Option<mpsc::Receiver<A11yEvent>>>;

    /// Perform a native interaction on an element.
    ///
    /// The `platform_handle` indexes into the adapter's internal handle table.
    async fn interact(
        &self,
        platform_handle: u64,
        pattern: InteractionPattern,
        params: InteractionParams,
    ) -> anyhow::Result<InteractionResult>;

    /// Get the interaction patterns supported by an element.
    async fn supported_patterns(&self, platform_handle: u64) -> Vec<InteractionPattern>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_target_is_read_as_the_user_wrote_it() {
        for desktop in ["desktop", "Desktop"] {
            let target = ConnectionTarget::parse(desktop).unwrap();
            assert!(matches!(target, ConnectionTarget::Desktop));
        }
        for pid in ["pid:1234", "PID: 1234"] {
            let target = ConnectionTarget::parse(pid).unwrap();
            assert!(matches!(target, ConnectionTarget::ProcessId(1234)));
        }
        let target = ConnectionTarget::parse("Notepad").unwrap();
        assert!(matches!(target, ConnectionTarget::WindowTitle(title) if title == "Notepad"));
    }

    #[test]
    fn a_pid_that_is_no_number_is_an_error() {
        for bad in ["pid:notanumber", "pid:", "pid:-1"] {
            let error = ConnectionTarget::parse(bad).unwrap_err();
            assert!(error.to_string().starts_with("Invalid PID"), "{error}");
        }
    }

    #[test]
    fn titles_are_the_same_in_any_case() {
        let title = |title: &str| ConnectionTarget::WindowTitle(title.to_string());
        assert!(title("Notepad").is_same_as(&title("notepad")));
        assert!(!title("Notepad").is_same_as(&title("Calculator")));
        assert!(!title("desktop").is_same_as(&ConnectionTarget::Desktop));
        assert!(!ConnectionTarget::ProcessId(1).is_same_as(&ConnectionTarget::ProcessId(2)));
    }
}
