//! The page-capacity rule: where an AUTOMATIC placement puts a new terminal.
//!
//! Every placement the operator did not make reads its loads from here. The
//! typed autonomous spawns — the gate continuation, the condition check, the
//! looping-agent spawn and the stewards — take [`page_loads`] and
//! [`PAGE_ZONE_CEILING`] but choose among their own `<kind>-<n>` pages
//! ([`super::spawn_pages`]). Every
//! [`TerminalManager::create`](super::TerminalManager::create) called with no
//! page (`POST /terminals` without `pageId`, the agent-facing tauri_proxy
//! create, the web-relay create, the SessionRegistry PTY and claude_cli
//! transports) is placed by [`pick_page`] here, which never chooses a typed
//! spawn page: those belong to their kind.
//! An explicit page and an adopted holder pane (`insert_with_io`) never come
//! through here, and neither does an OPERATOR spawn: the webview sends the
//! `default` page as `null`, so the Tauri `terminal_create` command (the one
//! operator-attended create) turns `None` into `"default"` with
//! [`operator_page`] before calling `create`.
//! `create`'s `None` therefore always means "place automatically". The
//! web-relay create (a remote machine's spawn onto this one) names no page on
//! this box at all, so it is placed automatically.
//!
//! **A page's load counts the rows a restore is about to bring back.** Right
//! after a restart the live terminal list is nearly empty while the boot
//! restore is still re-creating panes, so a live-only count let `default` take
//! new spawns before its restore re-added 58 rows (coord finding `8c9e1419`,
//! 2026-11-05). [`page_loads`] therefore adds, per page, each row of the
//! restorable set that is not bound to a live terminal, on the page it was
//! recorded on. The restorable set is read under the same boot classification
//! `terminal_session_list_open` uses
//! ([`crate::session::shutdown_marker::restore_admission_inputs`]), so the
//! picker and the restore agree about which rows are coming back.
//!
//! What counts, and the known edges:
//! - A restored row bound to a live terminal counts once, through the live
//!   terminal (on that terminal's page, so a moved pane counts where it is).
//!   Between a restored pane's create and its record's rebind, the row still
//!   names the old terminal id and the session counts twice for that moment;
//!   the error is always an overcount, never an under-fill.
//! - A row THIS process closed (a pane that exited since boot) is never
//!   awaiting restore — no restore in this process brings it back — so it does
//!   not count, although the restorable set keeps it for a while for the NEXT
//!   boot.
//! - A prior-boot row the boot restore gave up on stops counting: its create
//!   made no tab, its resume ended failed, or its lost holder's pane was left to
//!   the declined banner. The webview says so per row ([`RestoreDeclines`]), in
//!   memory only, so the next boot still offers the row. A row that can still
//!   resolve in this process is never marked: one skipped as live, one waiting
//!   for an account choice, one refused while the holder sweep is unsettled.
//! - The rows of a page no window owns keep counting for the life of the process
//!   (or until the store prunes them): nothing restores that page, so nothing
//!   declines them either. "The restore has run" is no signal, because it is
//!   gated per page and marks rows one at a time. Counting them costs automatic
//!   placements that page's room, and placing a new session onto a page its
//!   restore then refills is the defect this fixes.
//! - A create still in flight is not in the live list yet, so the pick itself
//!   reserves the page ([`PageHold`]) until the create returns: two overlapping
//!   unpaged creates never both take a page's last zone. The hold counts for
//!   other unpaged picks only, not in [`page_loads`]: that function runs under
//!   the typed spawns' own reservation lock (`spawn_pages::place`), and they
//!   never share a page with an unpaged pick. A create onto a NAMED page takes
//!   no hold, so one in flight there is still uncounted.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use super::types::TerminalInfo;
use super::TerminalManager;
use crate::session::session_lifecycle_store::{SessionLifecycleStore, TerminalSessionRecord};

/// The page every unpaged placement prefers while it has room.
const DEFAULT_PAGE: &str = "default";

/// Terminals a page holds before an automatic placement treats it as full.
///
/// The frontend `useZoneLayout.ts` `full-grid` layout lays out 9 zones (a 3×3
/// grid) per page; past that, the page renders a scrolling flow-grid instead,
/// so nothing is hidden. What the ceiling buys is render cost and
/// findability: the picker spreads automatic placements across pages with
/// room instead of piling them onto one.
pub(crate) const PAGE_ZONE_CEILING: usize = 9;

/// Choose the page an automatic placement lands on, from per-page `loads`.
///
/// Prefers, in order: `"default"` while under `ceiling`; then any other page
/// under it (fewest first, ties broken by the smallest page id, for
/// determinism); else a page from `mint`. A page absent from `loads` is
/// treated as load 0 — in particular an absent `"default"` is treated as
/// empty. The picker decides only among the pages PRESENT in `loads` plus the
/// implicit `"default"`.
pub(crate) fn pick_page(
    loads: &[(String, usize)],
    ceiling: usize,
    mint: impl FnOnce() -> String,
) -> String {
    let default_load = loads
        .iter()
        .find(|(p, _)| p == DEFAULT_PAGE)
        .map(|(_, c)| *c)
        .unwrap_or(0);
    if default_load < ceiling {
        return DEFAULT_PAGE.to_string();
    }

    let best = loads
        .iter()
        .filter(|(p, c)| p != DEFAULT_PAGE && *c < ceiling)
        .min_by(|(pa, ca), (pb, cb)| ca.cmp(cb).then_with(|| pa.cmp(pb)));
    if let Some((page, _)) = best {
        return page.clone();
    }

    mint()
}

/// The page an OPERATOR-attended create lands on: the page named, else
/// `"default"`. The webview encodes the `default` page as `null`
/// (`useTerminalManager.ts`: `pageId !== "default" ? pageId : null`), so for
/// an operator `None` is the default page, never an automatic placement.
pub(crate) fn operator_page(page_id: Option<String>) -> String {
    page_id.unwrap_or_else(|| DEFAULT_PAGE.to_string())
}

/// The lifecycle store a running runner manages, for the placement sites that
/// hold an `AppHandle` (the gate continuation, the condition check, the
/// looping agent, `TerminalManager::create`). `None` only where it is not
/// managed; the loads are then the live terminals alone.
pub(crate) fn lifecycle_store(app: &tauri::AppHandle) -> Option<Arc<SessionLifecycleStore>> {
    use tauri::Manager;
    app.try_state::<Arc<SessionLifecycleStore>>()
        .map(|s| s.inner().clone())
}

/// The boot facts the loads are read under: the restorable set's two
/// admission inputs, and the instant this process booted.
#[derive(Debug, Clone, Copy)]
struct RestoreView {
    prior_marker_at: Option<i64>,
    boot_was_clean: bool,
    /// `None` before the boot is classified; nothing is then known to have
    /// been closed by this process.
    booted_at_ms: Option<i64>,
}

impl RestoreView {
    /// This process's view — the same classification
    /// `terminal_session_list_open` reads the restore set under.
    fn current() -> Self {
        let (prior_marker_at, boot_was_clean) =
            crate::session::shutdown_marker::restore_admission_inputs();
        Self {
            prior_marker_at,
            boot_was_clean,
            booted_at_ms: crate::session::shutdown_marker::boot_classification()
                .map(|c| c.booted_at_ms),
        }
    }

    /// Whether `row` was closed by this process — an exit since boot, which
    /// no restore in this process will bring back.
    fn closed_since_boot(&self, row: &TerminalSessionRecord) -> bool {
        matches!((row.closed_at, self.booted_at_ms), (Some(closed), Some(boot)) if closed >= boot)
    }
}

/// A recorded page id as the webview reads it: blank means `"default"`
/// (`useTerminalPages.ts`, `t.pageId || t.page_id || "default"`).
fn normalized_page(page_id: &str) -> &str {
    if page_id.is_empty() {
        DEFAULT_PAGE
    } else {
        page_id
    }
}

/// Pure core of [`page_loads`]: live terminals per page, plus each row of
/// `awaiting` whose `terminal_id` is blank or names no live terminal, on its
/// recorded page. Sorted by page id so the output is deterministic.
fn loads_from(live: &[TerminalInfo], awaiting: &[TerminalSessionRecord]) -> Vec<(String, usize)> {
    let mut per_page: HashMap<String, usize> = HashMap::new();
    let live_ids: HashSet<&str> = live.iter().map(|t| t.id.as_str()).collect();
    for info in live {
        *per_page
            .entry(normalized_page(&info.page_id).to_string())
            .or_insert(0) += 1;
    }
    for row in awaiting {
        if row.terminal_id.is_empty() || !live_ids.contains(row.terminal_id.as_str()) {
            *per_page
                .entry(normalized_page(&row.page_id).to_string())
                .or_insert(0) += 1;
        }
    }
    let mut loads: Vec<(String, usize)> = per_page.into_iter().collect();
    loads.sort();
    loads
}

/// [`page_loads`] under an explicit [`RestoreView`].
///
/// The store and the terminal list are read one after the other, not as one
/// snapshot; a spawn or exit between the two reads is at worst a transient
/// miscount of one.
fn page_loads_under(
    tm: &TerminalManager,
    store: Option<&SessionLifecycleStore>,
    view: RestoreView,
) -> Vec<(String, usize)> {
    let restorable = store
        .map(|s| s.restorable_records(view.prior_marker_at, view.boot_was_clean))
        .unwrap_or_default();
    let awaiting = awaiting_restore(restorable, view, tm.restore_declines());
    loads_from(&tm.list(), &awaiting)
}

/// The sessions whose restore in THIS process ended without one, by Claude
/// session id: one set per [`TerminalManager`], never persisted.
#[derive(Debug, Default)]
pub(crate) struct RestoreDeclines(Mutex<HashSet<String>>);

impl RestoreDeclines {
    /// The restore gave this session's row up.
    pub(crate) fn mark(&self, claude_session_id: &str) {
        self.set().insert(claude_session_id.to_string());
    }

    /// The row was restored or resumed after all.
    pub(crate) fn clear(&self, claude_session_id: &str) {
        self.set().remove(claude_session_id);
    }

    fn set(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The restorable rows a restore in THIS process may still bring back: the
/// set minus the rows this process closed and the ones its restore gave up on
/// (see the module doc).
fn awaiting_restore(
    restorable: Vec<TerminalSessionRecord>,
    view: RestoreView,
    declines: &RestoreDeclines,
) -> Vec<TerminalSessionRecord> {
    let declined = declines.set();
    restorable
        .into_iter()
        .filter(|row| !view.closed_since_boot(row) && !declined.contains(&row.claude_session_id))
        .collect()
}

/// Per-page load: live terminals, plus the rows awaiting restore that are not
/// bound to a live terminal yet (see the module doc).
pub(crate) fn page_loads(
    tm: &TerminalManager,
    store: Option<&SessionLifecycleStore>,
) -> Vec<(String, usize)> {
    page_loads_under(tm, store, RestoreView::current())
}

/// The loads an unpaged placement chooses among: every page but the typed
/// spawn pages (`post-merge-1`, `impl-2`, …), which hold only their own kind
/// and are filled through [`super::spawn_pages::place`].
fn untyped_loads(loads: Vec<(String, usize)>) -> Vec<(String, usize)> {
    loads
        .into_iter()
        .filter(|(page, _)| !super::spawn_pages::is_spawn_group_page(page))
        .collect()
}

/// The pages picked for creates still in flight, counted per page: one table
/// per [`TerminalManager`], next to the live list it completes.
#[derive(Debug, Clone, Default)]
pub(crate) struct PageHolds(Arc<Mutex<HashMap<String, usize>>>);

/// A picked page, reserved until dropped. The create holds it until its
/// terminal is in the live list (or it failed). A terminal already listed while
/// its hold is still there counts twice for that moment: an overcount, never an
/// under-fill.
///
/// Never drop one while holding the manager's session lock: a pick takes the
/// two the other way round.
#[derive(Debug)]
#[must_use = "dropping the hold frees the page's zone for the next pick"]
pub(crate) struct PageHold {
    page_id: String,
    holds: PageHolds,
}

impl PageHold {
    pub(crate) fn page_id(&self) -> &str {
        &self.page_id
    }
}

impl Drop for PageHold {
    fn drop(&mut self) {
        let mut held = self.holds.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(n) = held.get_mut(&self.page_id) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                held.remove(&self.page_id);
            }
        }
    }
}

/// The loads are read under the hold table's lock, so a create that lists its
/// terminal and drops its hold cannot slip between the read and this pick's
/// own hold.
fn pick_under(
    tm: &TerminalManager,
    store: Option<&SessionLifecycleStore>,
    view: RestoreView,
) -> PageHold {
    let holds = tm.page_holds().clone();
    let mut held = holds.0.lock().unwrap_or_else(PoisonError::into_inner);
    let mut per_page: HashMap<String, usize> = untyped_loads(page_loads_under(tm, store, view))
        .into_iter()
        .collect();
    for (page, n) in held.iter() {
        *per_page.entry(page.clone()).or_insert(0) += n;
    }
    let loads: Vec<(String, usize)> = per_page.into_iter().collect();
    let page_id = pick_page(&loads, PAGE_ZONE_CEILING, || {
        uuid::Uuid::new_v4().to_string()
    });
    *held.entry(page_id.clone()).or_insert(0) += 1;
    drop(held);
    PageHold { page_id, holds }
}

/// The page a new automatically placed session lands on: [`pick_page`] over
/// [`page_loads`] at [`PAGE_ZONE_CEILING`], minting a fresh uuid page when
/// every page is full. Reserved until the returned hold is dropped.
pub(crate) fn pick_page_for_new_session(
    tm: &TerminalManager,
    store: Option<&SessionLifecycleStore>,
) -> PageHold {
    pick_under(tm, store, RestoreView::current())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const MINTED: &str = "MINTED";

    /// This process booted at this instant in every record-aware test.
    const BOOT_MS: i64 = 1_000_000;

    /// An explicit view, so no test depends on the process-wide boot
    /// classification (another test in the binary could latch it).
    const VIEW: RestoreView = RestoreView {
        prior_marker_at: None,
        boot_was_clean: false,
        booted_at_ms: Some(BOOT_MS),
    };

    fn loads(tm: &TerminalManager, store: &SessionLifecycleStore) -> Vec<(String, usize)> {
        page_loads_under(tm, Some(store), VIEW)
    }

    fn pick(tm: &TerminalManager, store: &SessionLifecycleStore) -> String {
        pick_under(tm, Some(store), VIEW).page_id().to_string()
    }

    fn resolved(
        tm: &TerminalManager,
        named: Option<String>,
        store: &SessionLifecycleStore,
    ) -> String {
        tm.resolve_page_id(named, Some(store)).0
    }

    fn page(id: &str, n: usize) -> (String, usize) {
        (id.to_string(), n)
    }

    // ---- pick_page (moved from agent_runtime.rs) ----

    #[test]
    fn an_unpaged_placement_never_picks_a_typed_spawn_page() {
        let loads = untyped_loads(vec![
            page("default", PAGE_ZONE_CEILING),
            page("impl-1", 1),
            page("checks-1", 0),
            page("p-operator", 4),
        ]);
        assert_eq!(
            pick_page(&loads, PAGE_ZONE_CEILING, || MINTED.to_string()),
            "p-operator"
        );
        let only_typed = untyped_loads(vec![
            page("default", PAGE_ZONE_CEILING),
            page("stewards-1", 0),
        ]);
        assert_eq!(
            pick_page(&only_typed, PAGE_ZONE_CEILING, || MINTED.to_string()),
            MINTED
        );
    }

    #[test]
    fn pick_page_default_under_ceiling_picks_default() {
        let loads = [page("default", 3), page("p1", 9)];
        assert_eq!(pick_page(&loads, 9, || MINTED.to_string()), "default");
    }

    #[test]
    fn pick_page_default_full_picks_nonfull_other() {
        let loads = [page("default", 9), page("p1", 4)];
        assert_eq!(pick_page(&loads, 9, || MINTED.to_string()), "p1");
        let loads = [page("default", 12), page("p1", 4)];
        assert_eq!(pick_page(&loads, 9, || MINTED.to_string()), "p1");
    }

    #[test]
    fn pick_page_default_full_picks_fewest_terminals() {
        let loads = [
            page("default", 9),
            page("p1", 7),
            page("p2", 2),
            page("p3", 5),
        ];
        assert_eq!(pick_page(&loads, 9, || MINTED.to_string()), "p2");
    }

    #[test]
    fn pick_page_tie_breaks_lexicographically() {
        let loads = [page("default", 9), page("p_b", 3), page("p_a", 3)];
        assert_eq!(pick_page(&loads, 9, || MINTED.to_string()), "p_a");
    }

    #[test]
    fn pick_page_everything_full_mints() {
        let loads = [page("default", 9), page("p1", 9), page("p2", 11)];
        assert_eq!(pick_page(&loads, 9, || MINTED.to_string()), MINTED);
    }

    #[test]
    fn pick_page_empty_loads_picks_default() {
        let loads: [(String, usize); 0] = [];
        assert_eq!(pick_page(&loads, 9, || MINTED.to_string()), "default");
    }

    // ---- record-aware loads ----

    /// A restorable row, as `record_open` would hold it.
    fn row(session: &str, page_id: &str, terminal_id: &str) -> TerminalSessionRecord {
        serde_json::from_value(serde_json::json!({
            "claudeSessionId": session,
            "configDir": null,
            "workingDir": "/repo",
            "pageId": page_id,
            "zoneIndex": 0,
            "title": null,
            "terminalId": terminal_id,
            "openedAt": 0,
            "lastSeenAt": 0,
            "state": "open",
            "closedAt": null,
            "closeReason": null,
        }))
        .expect("a minimal open record deserializes")
    }

    fn rows_on(page_id: &str, n: usize) -> Vec<TerminalSessionRecord> {
        (0..n)
            .map(|i| row(&format!("{page_id}-s{i}"), page_id, ""))
            .collect()
    }

    /// A live terminal on `page_id` held under `id` in a real manager.
    fn live(tm: &TerminalManager, id: &str, page_id: &str) {
        let session = Arc::new(crate::terminal::session::tests::make_test_session_with_id(
            id,
        ));
        session.set_page(page_id.to_string());
        tm.insert_for_test(id, session);
    }

    /// A store holding `rows`, every one of which the restorable read admits
    /// under [`VIEW`].
    fn store_with(rows: Vec<TerminalSessionRecord>) -> (tempfile::TempDir, SessionLifecycleStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
        let n = rows.len();
        for r in rows {
            store.record_open(r);
        }
        assert_eq!(
            store
                .restorable_records(VIEW.prior_marker_at, VIEW.boot_was_clean)
                .len(),
            n,
            "every fixture row must be restorable"
        );
        (dir, store)
    }

    /// The incident: 58 rows awaiting restore on `default`, 0 live. A live-only
    /// count reads `default` as empty and hands it the new session; the
    /// record-aware count reads it as full.
    #[test]
    fn rows_awaiting_restore_fill_their_page_for_a_new_session() {
        let tm = TerminalManager::new();
        let (_dir, store) = store_with(rows_on("default", 58));
        assert_eq!(
            loads(&tm, &store),
            vec![page("default", 58)],
            "58 restorable rows count on default with nothing live"
        );
        let picked = pick(&tm, &store);
        assert_ne!(
            picked, "default",
            "default is full of rows awaiting restore"
        );
        assert_eq!(
            picked.len(),
            36,
            "no other page exists, so a uuid page is minted"
        );
    }

    /// The incident case with a page that has room: the new session goes
    /// there, not to the `default` its restore is about to refill.
    #[test]
    fn rows_awaiting_restore_send_a_new_session_to_the_page_with_room() {
        let tm = TerminalManager::new();
        live(&tm, "t-p1", "p1");
        let (_dir, store) = store_with(rows_on("default", 58));
        assert_eq!(loads(&tm, &store), vec![page("default", 58), page("p1", 1)]);
        assert_eq!(pick(&tm, &store), "p1");
    }

    #[test]
    fn a_restored_row_bound_to_a_live_terminal_counts_once() {
        let tm = TerminalManager::new();
        live(&tm, "term-restored", "p1");
        let (_dir, store) = store_with(vec![row("s-restored", "p1", "term-restored")]);
        assert_eq!(loads(&tm, &store), vec![page("p1", 1)]);
    }

    /// A row naming a terminal that is not live (the pane died with the
    /// runner) still awaits restore, and counts on its recorded page.
    #[test]
    fn a_row_whose_terminal_is_gone_counts_on_its_recorded_page() {
        let tm = TerminalManager::new();
        live(&tm, "term-other", "p2");
        let (_dir, store) = store_with(vec![row("s-gone", "p1", "term-dead")]);
        assert_eq!(loads(&tm, &store), vec![page("p1", 1), page("p2", 1)]);
    }

    #[test]
    fn a_page_with_nine_restorable_rows_is_full() {
        let mut rows = rows_on("default", 9);
        rows.extend(rows_on("p1", 9));
        rows.extend(rows_on("p2", 8));
        let tm = TerminalManager::new();
        let (_dir, store) = store_with(rows);
        assert_eq!(
            loads(&tm, &store),
            vec![page("default", 9), page("p1", 9), page("p2", 8)]
        );
        assert_eq!(pick(&tm, &store), "p2");
    }

    #[test]
    fn every_page_full_mints_a_new_page() {
        let tm = TerminalManager::new();
        for i in 0..9 {
            live(&tm, &format!("t-p1-{i}"), "p1");
        }
        let mut rows = rows_on("default", 5);
        rows.extend((0..4).map(|i| row(&format!("d-extra-{i}"), "", "")));
        let (_dir, store) = store_with(rows);
        assert_eq!(
            loads(&tm, &store),
            vec![page("default", 9), page("p1", 9)],
            "a blank recorded page counts as default"
        );
        let picked = pick(&tm, &store);
        assert!(
            picked != "default" && picked != "p1" && picked.len() == 36,
            "every page full → a fresh uuid page, got {picked}"
        );
    }

    /// `TerminalManager::create`'s page step on a real manager: with no page
    /// (`POST /terminals` without `pageId`, a steward, a SessionRegistry
    /// transport — all reach `create(…, None, …)`) it resolves through the
    /// picker, not to the `default` its restore is about to refill.
    #[test]
    fn an_unpaged_create_resolves_through_the_picker() {
        let tm = TerminalManager::new();
        live(&tm, "t-p1", "p1");
        let (_dir, store) = store_with(rows_on("default", 58));
        assert_eq!(resolved(&tm, None, &store), "p1");
    }

    /// A row the restore gave up on frees its page's room, and takes it again
    /// when the row comes back after all.
    #[test]
    fn a_declined_row_stops_counting_until_it_is_restored() {
        let tm = TerminalManager::new();
        let rows = rows_on("default", PAGE_ZONE_CEILING);
        let declined = rows[0].claude_session_id.clone();
        let (_dir, store) = store_with(rows);
        assert_ne!(pick(&tm, &store), "default", "the restore will fill it");

        tm.restore_declines().mark(&declined);
        assert_eq!(
            loads(&tm, &store),
            vec![page("default", PAGE_ZONE_CEILING - 1)]
        );
        assert_eq!(pick(&tm, &store), "default");

        tm.restore_declines().clear(&declined);
        assert_ne!(pick(&tm, &store), "default");
    }

    /// Two creates overlap on a page with one zone left: the first one's hold
    /// sends the second elsewhere, and a create that ends frees the zone.
    #[test]
    fn overlapping_picks_do_not_share_a_last_zone() {
        let tm = TerminalManager::new();
        for i in 0..PAGE_ZONE_CEILING - 1 {
            live(&tm, &format!("t-{i}"), "default");
        }
        let (_dir, store) = store_with(Vec::new());
        let (first, hold) = tm.resolve_page_id(None, Some(&store));
        assert_eq!(first, "default");
        assert!(hold.is_some(), "an automatic pick is held");
        assert_eq!(
            loads(&tm, &store),
            vec![page("default", PAGE_ZONE_CEILING - 1)],
            "a hold is not in the loads the typed spawns read"
        );

        // A burst with every page full shares the one page it minted.
        let (second, second_hold) = tm.resolve_page_id(None, Some(&store));
        assert_ne!(second, "default");
        let (third, third_hold) = tm.resolve_page_id(None, Some(&store));
        assert_eq!(third, second);

        // The first create failed: its zone is free again.
        drop(hold);
        assert_eq!(resolved(&tm, None, &store), "default");
        drop((second_hold, third_hold));
        assert!(tm.page_holds().0.lock().unwrap().is_empty());

        // A page the caller named is never held.
        assert!(tm
            .resolve_page_id(Some("default".to_string()), Some(&store))
            .1
            .is_none());
    }

    /// `create` keeps the hold for its whole body: bound to a name before the
    /// spawn, so it is dropped at return, after the session lock's guard.
    #[test]
    fn create_holds_its_page_until_it_returns() {
        let src = include_str!("manager.rs");
        let create = src.split_once("    pub fn create(").expect("create").1;
        let create = create.split_once("\n    }\n").expect("its end").0;
        let bound = create
            .find("let (page_id, _page_hold) = self.resolve_page_id(")
            .expect("the hold is bound to a name");
        let spawned = create.find("TerminalSession::spawn(").expect("the spawn");
        assert!(bound < spawned);
        assert!(!create.contains("drop(_page_hold)"));
    }

    /// An explicit page is the caller's (an operator spawning on the page they
    /// are looking at), even onto a full one.
    #[test]
    fn an_explicit_page_is_honoured() {
        let tm = TerminalManager::new();
        let (_dir, store) = store_with(rows_on("default", 58));
        assert_eq!(
            resolved(&tm, Some("default".to_string()), &store),
            "default"
        );
        assert_eq!(resolved(&tm, Some("p-op".to_string()), &store), "p-op");
    }

    /// A pane this process saw exit is not awaiting restore; a prior-boot
    /// closed row and an open row still are.
    #[test]
    fn a_row_closed_since_boot_is_not_awaiting_restore() {
        let closed_at = |session: &str, at: i64| {
            let mut r = row(session, "p1", "term-gone");
            r.state = "closed".to_string();
            r.close_reason = Some("pty-exit".to_string());
            r.closed_at = Some(at);
            r
        };
        let rows = vec![
            closed_at("exited-after-boot", BOOT_MS + 5),
            closed_at("exited-at-boot", BOOT_MS),
            closed_at("exited-before-boot", BOOT_MS - 5),
            row("open-awaiting", "p1", ""),
        ];
        let kept: Vec<String> = awaiting_restore(rows, VIEW, &RestoreDeclines::default())
            .into_iter()
            .map(|r| r.claude_session_id)
            .collect();
        assert_eq!(kept, vec!["exited-before-boot", "open-awaiting"]);

        let unclassified = RestoreView {
            booted_at_ms: None,
            ..VIEW
        };
        assert_eq!(
            awaiting_restore(
                vec![closed_at("exited", BOOT_MS + 5)],
                unclassified,
                &RestoreDeclines::default(),
            )
            .len(),
            1,
            "before the boot is classified nothing is known to be this process's exit"
        );
    }

    /// The operator's wire encoding: `null` is the `default` page, even when
    /// `default` is full — an operator spawning there means it.
    #[test]
    fn an_operator_spawn_with_no_page_stays_on_default() {
        assert_eq!(operator_page(None), "default");
        assert_eq!(operator_page(Some("p-op".to_string())), "p-op");
        let tm = TerminalManager::new();
        let (_dir, store) = store_with(rows_on("default", 58));
        assert_eq!(resolved(&tm, Some(operator_page(None)), &store), "default");
    }

    #[test]
    fn no_store_counts_live_terminals_only() {
        let tm = TerminalManager::new();
        live(&tm, "t1", "default");
        assert_eq!(page_loads(&tm, None), vec![page("default", 1)]);
        assert_eq!(pick_page_for_new_session(&tm, None).page_id(), "default");
    }
}
