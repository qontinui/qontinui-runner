//! Reading the disk with a limit. A folder on a drive that does not answer blocks
//! its reader for ever, and the pass must not wait for that.

use std::time::Duration;

use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;
use tokio::sync::Semaphore;
use tokio::time::timeout;

/// Do `work` off the async executor and wait for it for `limit` at most. What
/// takes longer goes on by itself and keeps its place in `line` until it ends, so
/// that readers that hang do not become more and more.
pub(super) async fn within<T: Send + 'static>(
    limit: Duration,
    line: &'static Semaphore,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    let done = async {
        let place = line.acquire().await.map_err(|e| e.to_string())?;
        let work = move || {
            let _until_its_end = place;
            work()
        };
        spawn_blocking_tracked(work)
            .await
            .map_err(|e| e.to_string())
    };
    timeout(limit, done)
        .await
        .unwrap_or_else(|_| Err(format!("no answer within {} seconds", limit.as_secs())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    #[tokio::test]
    async fn a_reader_that_hangs_is_left_behind_and_keeps_its_place() {
        static LINE: Semaphore = Semaphore::const_new(1);
        let limit = Duration::from_millis(50);
        assert_eq!(within(limit * 100, &LINE, || 7).await, Ok(7));
        let (go_on, waits) = channel::<()>();
        let hangs = within(limit, &LINE, move || waits.recv().is_ok()).await;
        assert!(hangs.is_err());
        // Nobody else hangs beside it.
        assert!(within(limit, &LINE, || 8).await.is_err());
        go_on.send(()).unwrap();
        assert_eq!(within(limit * 100, &LINE, || 9).await, Ok(9));
    }
}
