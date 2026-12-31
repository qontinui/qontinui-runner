/**
 * Settings, Runner Errors: what the runner logged about itself, and what is
 * being done about each error.
 *
 * Two views over `GET /runner-errors`. A runner of the organisation that owns
 * the runner's source shows who works on what; every other one shows what to do
 * now. All words and the order are in `runnerErrorsHelpers.ts`.
 *
 * Plan `2026-12-30-runner-errors-start-their-own-investigation`, Phase 14.
 */

import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { openUrl } from "@tauri-apps/plugin-opener";
import { Bug, ChevronDown, ChevronRight, RefreshCw } from "lucide-react";
import { useLogSourceCount } from "@/hooks/useLogSourceCount";
import { tracedFetch, useApiBase } from "@/lib/runner-api";
import { onShowRunnerError, takeWantedRunnerError } from "@/lib/show-runner-error";
import { describeThrown } from "@/lib/utils";
import { webAppOrigin } from "@/lib/webApp";
import { Button, EmptyState, StatusBanner } from "@/components/ui";
import {
  applyCredentialDarkSignal,
  credentialDarkFromPostureSnapshot,
  credentialDarkPresentation,
  effectiveCredentialDark,
  GET_COORD_CREDENTIAL_POSTURE_CMD,
  normalizeCredentialDarkSignal,
  type CredentialDarkSignal,
} from "../web-integration-banner-logic";
import { buildEgressRows, tenantPolicyLink } from "./egressPrivacyHelpers";
import { PublicReport, RunnerErrorDetails, RunnerErrorRow, WebLink } from "./RunnerErrorRow";
import {
  askedText,
  countsSentence,
  externalRows,
  externalSentence,
  firstSentence,
  footnotes,
  issueSearchUrl,
  NEXT_STEP_WORDS,
  operatorRows,
  recordingSentence,
  results,
  sessionSentence,
  telemetrySentence,
  uncleanEndSentence,
  versionSentence,
  timeOf,
  viewOf,
  whatIsNotKnown,
  type Banner,
  type ExternalRow,
  type NextStep,
  type ResultKind,
  type Row,
  type RunnerError,
  type RunnerErrorList,
  type Tone,
} from "./runnerErrorsHelpers";
import { SectionHeader } from "./SectionHeader";
import type { LogFunction } from "./types";

const REFRESH_EVERY = 30_000;
/** From here on the opened row stands beside the list. */
const WIDE = "(min-width: 1600px)";

const goTo = (tab: string) =>
  window.dispatchEvent(new CustomEvent("ui-bridge-set-tab", { detail: { tab } }));

// ------------------------------------------------------------------------ data

function useRunnerErrors() {
  const apiBase = useApiBase();
  const [list, setList] = useState<RunnerErrorList | null>(null);
  const [failed, setFailed] = useState<string | null>(null);
  const [now, setNow] = useState(() => Date.now());

  const newest = useRef(0);

  const load = useCallback(async () => {
    const mine = ++newest.current;
    // A slow answer must not replace a later one.
    const isOutdated = () => mine !== newest.current;
    try {
      const response = await tracedFetch(`${apiBase}/runner-errors`);
      if (!response.ok) throw new Error(`the runner answered HTTP ${response.status}`);
      const answer = (await response.json()) as RunnerErrorList;
      if (isOutdated()) return;
      setList(answer);
      setFailed(null);
    } catch (err) {
      console.error("Failed to read the runner's errors:", err);
      if (isOutdated()) return;
      setFailed(describeThrown(err, "unknown reason"));
    }
    setNow(Date.now());
  }, [apiBase]);

  useEffect(() => {
    const first = setTimeout(() => void load(), 0);
    const timer = setInterval(() => void load(), REFRESH_EVERY);
    return () => {
      clearTimeout(first);
      clearInterval(timer);
    };
  }, [load]);

  return { apiBase, list, failed, now, load };
}

/** What the credential banner on top of the window says now. */
function useBanner(): Banner {
  const [bySource, setBySource] = useState<Record<string, CredentialDarkSignal>>({});
  useEffect(() => {
    let gone = false;
    const take = (signal: CredentialDarkSignal | null) => {
      if (!gone && signal) setBySource((before) => applyCredentialDarkSignal(before, signal));
    };
    invoke<unknown>(GET_COORD_CREDENTIAL_POSTURE_CMD)
      .then((raw) => take(credentialDarkFromPostureSnapshot(raw)))
      .catch((err) => console.error("Failed to read whether the sign-in holds:", err));
    const unlisten = listen<unknown>("autonomy-credential-dark", ({ payload }) =>
      take(normalizeCredentialDarkSignal(payload)),
    );
    return () => {
      gone = true;
      unlisten
        .then((stop) => stop())
        .catch((err) => console.error("Failed to stop listening for the sign-in:", err));
    };
  }, []);
  const signal = effectiveCredentialDark(bySource);
  return signal ? { headline: `${credentialDarkPresentation(signal).title}.` } : null;
}

function useWide(): boolean {
  const [wide, setWide] = useState(() => window.matchMedia?.(WIDE).matches ?? false);
  useEffect(() => {
    const query = window.matchMedia?.(WIDE);
    if (!query) return;
    const change = () => setWide(query.matches);
    query.addEventListener("change", change);
    return () => query.removeEventListener("change", change);
  }, []);
  return wide;
}

function useWebConsole(): string | null {
  const [origin, setOrigin] = useState<string | null>(null);
  useEffect(() => {
    void webAppOrigin().then(setOrigin);
  }, []);
  return origin;
}

// ----------------------------------------------------------------------- parts

/** A closed heading with its number. */
function Closed({
  id,
  title,
  count,
  startsOpen = false,
  children,
}: {
  id: string;
  title: string;
  count: number;
  /** The page was opened for an error in it. */
  startsOpen?: boolean;
  children: ReactNode;
}) {
  const [toggled, setToggled] = useState<boolean | null>(null);
  const open = toggled ?? startsOpen;
  if (count === 0) return null;
  const Chevron = open ? ChevronDown : ChevronRight;
  return (
    <section className="space-y-2" data-ui-bridge-id={`runner-errors.${id}`}>
      <button
        type="button"
        aria-expanded={open}
        onClick={() => setToggled(!open)}
        className="flex items-center gap-1 text-xs text-muted-foreground hover:text-foreground"
      >
        <Chevron className="w-3.5 h-3.5" />
        {title} ({count})
      </button>
      {open && <ul className="space-y-2">{children}</ul>}
    </section>
  );
}

function Group({ id, title, children }: { id: string; title: string; children: ReactNode }) {
  return (
    <section className="space-y-2" data-ui-bridge-id={`runner-errors.${id}`}>
      <h4 className="text-sm font-medium">{title}</h4>
      <ul className="space-y-2">{children}</ul>
    </section>
  );
}

const BANNERS: Record<Tone, string> = {
  bad: "error",
  open: "warning",
  good: "success",
  quiet: "idle",
};

interface ViewProps {
  list: RunnerErrorList;
  now: number;
  banner: Banner;
  apiBase: string;
  web: string | null;
  onLog: LogFunction;
  reload: () => Promise<void>;
  /** The error the page was opened for. */
  wanted: string | null;
}

/** The list, and beside it on a wide window the opened row, with its name. */
function Beside({
  wide,
  title,
  side,
  children,
}: {
  wide: boolean;
  title?: string;
  side: ReactNode;
  children: ReactNode;
}) {
  if (!wide) return <div className="space-y-4">{children}</div>;
  return (
    <div className="grid grid-cols-2 gap-4 items-start">
      <div className="space-y-4 min-w-0">{children}</div>
      <div className="sticky top-0 min-w-0 space-y-3 rounded-lg bg-card/50 p-3">
        <h4 className="text-sm font-medium">{title}</h4>
        {side}
      </div>
    </div>
  );
}

/** That the runner ended by itself, with the way to what may have gone with it. */
function UncleanEnd({ list, now }: { list: RunnerErrorList; now: number }) {
  const text = uncleanEndSentence(list, now);
  if (!text) return null;
  return (
    <p data-ui-bridge-id="runner-errors.unclean-end">
      {text}{" "}
      <button
        type="button"
        onClick={() => goTo("terminal")}
        className="text-primary hover:underline"
      >
        Open Terminal
      </button>
    </p>
  );
}

// --------------------------------------------------------------- the operator's

function OperatorView({ list, now, banner, apiBase, web, onLog, reload, wanted }: ViewProps) {
  const wide = useWide();
  const rows = useMemo(() => operatorRows(list, now), [list, now]);
  // `undefined`: nobody has chosen yet.
  const [result, setResult] = useState<ResultKind | null | undefined>(undefined);
  const [chosen, setChosen] = useState<string | null | undefined>(undefined);
  const [asking, setAsking] = useState<string | null>(null);
  const [asked, setAsked] = useState<{ sig: string; state?: string; text: string } | null>(null);

  const inGroup = (group: Row["group"]["in"]) => rows.filter((row) => row.group.in === group);
  const nobody = inGroup("nobody");
  const unsure = inGroup("unsure");
  const somebody = inGroup("somebody");
  const has = (row: Row, sig: string) => row.errors.some((error) => error.sig === sig);
  const start = (wanted && rows.find((row) => has(row, wanted))?.key) || null;
  const first = wide ? ((nobody[0] ?? unsure[0] ?? somebody[0])?.key ?? null) : null;
  const openKey = chosen === undefined ? (start ?? first) : chosen;
  const opened = rows.find((row) => row.key === openKey);
  const atStart = opened?.group.in === "result" && start ? opened.group.kind : null;
  const shown = result === undefined ? atStart : result;
  const startsOpen = (group: Row[]) => group.some((row) => row.key === start);

  const ask = async ({ sig, state }: RunnerError) => {
    setAsking(sig);
    try {
      const response = await tracedFetch(`${apiBase}/runner-errors/${sig}/report`, {
        method: "POST",
      });
      const text = askedText(await response.json(), now);
      setAsked({ sig, state, text });
      onLog("info", text);
      await reload();
    } catch (err) {
      console.error("Failed to ask for a look at an error:", err);
      setAsked({ sig, state, text: `Not reported: ${describeThrown(err, "unknown reason")}.` });
    } finally {
      setAsking(null);
    }
  };

  const details = (row: Row) => (
    <div className="space-y-4">
      {row.errors.map((error) => (
        <RunnerErrorDetails key={error.sig} error={error} list={list} now={now} web={web} />
      ))}
    </div>
  );

  const line = (row: Row) => {
    const [error] = row.errors;
    const { sig } = error;
    // Once the error is somewhere else, the row says what holds now.
    const answered =
      asked && row.errors.some((e) => e.sig === asked.sig && e.state === asked.state);
    return (
      <RunnerErrorRow
        key={row.key}
        id={sig}
        title={row.title}
        tone={row.tone}
        errors={row.errors}
        says={row.says}
        answer={answered ? asked.text : undefined}
        scrollTo={row.key === start}
        list={list}
        now={now}
        open={row.key === openKey}
        onToggle={() => setChosen(row.key === openKey ? null : row.key)}
        actions={
          row.canAsk && (
            <Button
              size="sm"
              variant="outline"
              disabled={asking !== null}
              onClick={() => void ask(error)}
            >
              {asking === sig ? "Reporting…" : "Have it looked at"}
            </Button>
          )
        }
      >
        {wide ? undefined : details(row)}
      </RunnerErrorRow>
    );
  };

  const needs = firstSentence(list, banner, now);
  const unknown = whatIsNotKnown(list, now);
  const session = sessionSentence(list, now);
  const telemetry = tenantPolicyLink(web, "telemetry");
  const relayed = inGroup("relayed");
  const heldBack = inGroup("held_back");
  const ownChecks = inGroup("own_check");
  const counts = results(rows);

  return (
    <>
      <StatusBanner status={BANNERS[needs.tone]} data-ui-bridge-id="runner-errors.needs-you">
        <div className="flex items-center justify-between gap-3 text-sm">
          <span>{needs.text}</span>
          {needs.action === "sign_in" && (
            <Button size="sm" onClick={() => goTo("settings-account")}>
              Sign in
            </Button>
          )}
          {needs.action === "telemetry" && telemetry && (
            <WebLink to={telemetry}>Telemetry switch</WebLink>
          )}
        </div>
      </StatusBanner>

      <div className="space-y-1 text-sm">
        <p data-ui-bridge-id="runner-errors.counts">
          {unknown ? `${unknown} ${recordingSentence(list, now)}` : countsSentence(rows, list, now)}
        </p>
        {counts.length > 0 && (
          <p data-ui-bridge-id="runner-errors.results">
            Results:{" "}
            {counts.map(({ kind, count, words }, i) => (
              <span key={kind}>
                {i > 0 && ", "}
                <button
                  type="button"
                  aria-expanded={shown === kind}
                  onClick={() => {
                    setResult(shown === kind ? null : kind);
                    if (chosen === undefined) setChosen(openKey);
                  }}
                  className="text-primary hover:underline"
                >
                  {count} {words}
                </button>
              </span>
            ))}
            .
          </p>
        )}
        {session && (
          <p data-ui-bridge-id="runner-errors.session">
            {session.text}{" "}
            {session.gateId && web && (
              <WebLink to={`${web}/admin/coord/gates?gate=${session.gateId}`}>Show it</WebLink>
            )}
          </p>
        )}
        <UncleanEnd list={list} now={now} />
        {footnotes(list, now).map((note) => (
          <p key={note} className="text-xs text-muted-foreground">
            {note}
          </p>
        ))}
      </div>

      {list.entries.length === 0 && list.capturing && list.recording_since && (
        <EmptyState
          title="Nothing logged yet"
          description="This runner has logged no error of its own since it began to record."
        />
      )}

      <Beside
        wide={wide && opened !== undefined}
        title={opened?.title}
        side={opened && details(opened)}
      >
        {shown && (
          <Group
            id="result"
            title={counts.find(({ kind }) => kind === shown)?.words ?? "Nothing left here"}
          >
            {rows
              .filter(({ group }) => group.in === "result" && group.kind === shown)
              .map((row) => line(row))}
          </Group>
        )}
        {nobody.length > 0 && (
          <Group id="nobody" title="Nobody is working on these">
            {nobody.map(line)}
          </Group>
        )}
        {unsure.length > 0 && (
          <Group id="unsure" title="Not known whether somebody is working on these">
            {unsure.map(line)}
          </Group>
        )}
        <Closed
          id="held-back"
          title="Seen on one or two days, reported on the third"
          count={heldBack.length}
          startsOpen={startsOpen(heldBack)}
        >
          {heldBack.map(line)}
        </Closed>
        <Closed
          id="own-checks"
          title="Recorded by a check of their own; who works on them is not known here"
          count={ownChecks.length}
          startsOpen={startsOpen(ownChecks)}
        >
          {ownChecks.map(line)}
        </Closed>
        {somebody.length > 0 && (
          <Group id="somebody" title="Somebody is working on these">
            {somebody.map(line)}
          </Group>
        )}
        <Closed
          id="relayed"
          title="Raised by something the runner ran for you"
          count={relayed.length}
          startsOpen={startsOpen(relayed)}
        >
          {relayed.map(line)}
        </Closed>
      </Beside>

      <p className="text-xs text-muted-foreground" data-ui-bridge-id="runner-errors.switches">
        Sessions like these are switched on and off on the Spawns page of the web console; a session
        that is already open runs to its end. Whether this runner reports is the Telemetry switch,
        also in the web console.{" "}
        {web && <WebLink to={`${web}/admin/coord/spawns`}>Spawns page</WebLink>}{" "}
        {telemetry && <WebLink to={telemetry}>Telemetry switch</WebLink>}
      </p>
    </>
  );
}

// ------------------------------------------------------- the external operator's

type Update = { available: boolean; version?: string } | "unknown" | null;

/** Is a newer version out, and may this runner send error texts? */
function useVersionAndTelemetry(apiBase: string, now: number) {
  const [update, setUpdate] = useState<Update>(null);
  const [telemetry, setTelemetry] = useState<boolean | null>(null);
  useEffect(() => {
    let gone = false;
    type Answer = { success: boolean; data?: { available?: boolean; version?: string } };
    invoke<Answer>("check_for_updates")
      .then(({ success, data }) => {
        if (gone) return;
        const known = success && typeof data?.available === "boolean";
        setUpdate(
          known ? { available: data.available === true, version: data.version } : "unknown",
        );
      })
      .catch((err) => {
        console.error("Failed to check for a newer version:", err);
        if (!gone) setUpdate("unknown");
      });
    return () => {
      gone = true;
    };
  }, []);
  // Again with every reading of the list: right after a start nobody has
  // answered yet, and the switch can be turned at any time.
  useEffect(() => {
    let gone = false;
    tracedFetch(`${apiBase}/health`)
      .then((response) => response.json())
      .then((health: { data?: { egress?: unknown } }) => {
        const row = buildEgressRows(health.data?.egress).find(({ id }) => id === "telemetry");
        if (!gone) setTelemetry(row?.decided ? row.state === "on" : null);
      })
      .catch((err) => console.error("Failed to read the Telemetry switch:", err));
    return () => {
      gone = true;
    };
  }, [apiBase, now]);
  return { update, telemetry };
}

const STEP_TABS: Partial<Record<NextStep, string>> = {
  sign_in: "settings-account",
  free_disk: "settings-storage",
  check_connection: "settings-backend-connection",
  process_manager: "processes",
};

function ExternalView({ list, now, banner, apiBase, web, reload, wanted }: ViewProps) {
  const wide = useWide();
  const { update, telemetry } = useVersionAndTelemetry(apiBase, now);
  const sources = useLogSourceCount();
  const groups = useMemo(() => externalRows(list, banner, now), [list, banner, now]);
  const rows = [...groups.current, ...groups.relayed, ...groups.older];
  const [chosen, setChosen] = useState<string | null | undefined>(undefined);
  const start = wanted && rows.some(({ error }) => error.sig === wanted) ? wanted : null;
  const first = wide ? (groups.current[0]?.error.sig ?? null) : null;
  const openSig = chosen === undefined ? (start ?? first) : chosen;
  const startsOpen = (group: ExternalRow[]) => group.some(({ error }) => error.sig === start);
  /** How often the text of a public report was asked for. */
  const [reporting, setReporting] = useState({ sig: "", times: 0 });
  const opened = rows.find(({ error }) => error.sig === openSig);
  const telemetryLink = tenantPolicyLink(web, "telemetry");
  const os = navigator.platform || "unknown system";

  const noteOpened = async (sig: string) => {
    try {
      const url = `${apiBase}/runner-errors/${sig}/issue-opened`;
      const response = await tracedFetch(url, { method: "POST" });
      if (!response.ok) throw new Error(`the runner answered HTTP ${response.status}`);
      await reload();
    } catch (err) {
      console.error("Failed to note that a GitHub issue was opened:", err);
    }
  };

  const details = ({ error, step }: ExternalRow) => (
    <div className="space-y-4">
      <RunnerErrorDetails error={error} list={list} now={now} web={null} />
      {error.state === "own_check" && (
        <p className="text-xs">Also recorded as a finding in your organisation.</p>
      )}
      {step === "report" && (
        <PublicReport
          error={error}
          os={os}
          onOpened={() => void noteOpened(error.sig)}
          asked={reporting.sig === error.sig ? reporting.times : 0}
        />
      )}
    </div>
  );

  const line = (row: ExternalRow) => {
    const { error, title, says, step } = row;
    const open = error.sig === openSig;
    const reported = step === "report" && error.issue_opened_at;
    const disks = step === "free_disk" ? ` on ${list.critical_disks?.join(", ")}` : "";
    const act = () => {
      const tab = step && STEP_TABS[step];
      if (tab) goTo(tab);
      else if (reported) void openUrl(issueSearchUrl(error.sig));
      else {
        setChosen(error.sig);
        setReporting(({ times }) => ({ sig: error.sig, times: times + 1 }));
      }
    };
    return (
      <RunnerErrorRow
        key={error.sig}
        id={error.sig}
        title={title}
        says={says}
        tone={error.state === "relayed" ? "quiet" : "open"}
        errors={[error]}
        list={list}
        now={now}
        open={open}
        onToggle={() => setChosen(open ? null : error.sig)}
        scrollTo={error.sig === start}
        actions={
          step && (
            <>
              <Button size="sm" variant="outline" onClick={act}>
                {reported ? "See your report" : `${NEXT_STEP_WORDS[step]}${disks}`}
              </Button>
              {step === "report" && !reported && (
                <WebLink to={issueSearchUrl(error.sig)}>Is it reported already?</WebLink>
              )}
            </>
          )
        }
      >
        {wide ? undefined : details(row)}
      </RunnerErrorRow>
    );
  };

  const started = list.started_at ? Date.parse(list.started_at) : null;
  const isBefore = ({ error }: ExternalRow) =>
    started !== null && Date.parse(error.seen.last_seen) < started;
  const since = groups.current.filter((row) => !isBefore(row));
  const before = groups.current.filter(isBefore);
  const unknown = whatIsNotKnown(list, now);

  return (
    <>
      <div className="space-y-1 text-sm">
        <p data-ui-bridge-id="runner-errors.counts">
          {unknown ?? externalSentence(list, groups, now)}
        </p>
        <p data-ui-bridge-id="runner-errors.sends">
          Nobody is asked to look at these errors unless you report them.{" "}
          {telemetrySentence(telemetry)}{" "}
          {telemetryLink && <WebLink to={telemetryLink}>Telemetry switch</WebLink>}
        </p>
        <p className="flex items-center gap-2" data-ui-bridge-id="runner-errors.version">
          {versionSentence(update, list.version)}
          {update !== "unknown" && update?.available && (
            <Button size="sm" onClick={() => goTo("settings-updates")}>
              Update
            </Button>
          )}
        </p>
        <UncleanEnd list={list} now={now} />
        {footnotes(list, now).map((note) => (
          <p key={note} className="text-xs text-muted-foreground">
            {note}
          </p>
        ))}
      </div>

      <Beside
        wide={wide && opened !== undefined}
        title={opened?.title}
        side={opened && details(opened)}
      >
        {groups.current.length > 0 && (
          <Group id="current" title={`Seen in the version you run (${list.version})`}>
            {since.map(line)}
            {started !== null && before.length > 0 && (
              <li className="border-t border-border pt-1 text-xs text-muted-foreground">
                The runner was started at {timeOf(started, now)}. Below: before that.
              </li>
            )}
            {before.map(line)}
          </Group>
        )}
        <Closed
          id="relayed"
          title="Raised by something the runner ran for you"
          count={groups.relayed.length}
          startsOpen={startsOpen(groups.relayed)}
        >
          {groups.relayed.map(line)}
        </Closed>
        <Closed
          id="older"
          title="Seen only in older versions"
          count={groups.older.length}
          startsOpen={startsOpen(groups.older)}
        >
          {groups.older.map(line)}
        </Closed>
      </Beside>

      <p className="text-xs text-muted-foreground" data-ui-bridge-id="runner-errors.applications">
        {sources === 0
          ? "Errors of your own applications can be watched too, once the runner knows where they log. "
          : "Errors of your own applications are in the Error Monitor. "}
        <button
          type="button"
          onClick={() => goTo(sources === 0 ? "settings-log-sources" : "error-monitor")}
          className="text-primary hover:underline"
        >
          {sources === 0 ? "Add a log source" : "Open the Error Monitor"}
        </button>
      </p>
    </>
  );
}

// -------------------------------------------------------------------- the page

export function RunnerErrorsSettings({ onLog }: { onLog: LogFunction }) {
  const { apiBase, list, failed, now, load } = useRunnerErrors();
  const banner = useBanner();
  const web = useWebConsole();
  const [wanted, setWanted] = useState(() => ({ sig: takeWantedRunnerError(), times: 0 }));

  useEffect(
    () =>
      onShowRunnerError(() => {
        const sig = takeWantedRunnerError();
        if (sig) setWanted(({ times }) => ({ sig, times: times + 1 }));
      }),
    [],
  );

  const View = list && viewOf(list) === "external" ? ExternalView : OperatorView;
  return (
    <div className="space-y-4" data-ui-bridge-id="settings.runner-errors">
      <div className="flex items-start justify-between gap-3">
        <SectionHeader
          icon={<Bug />}
          title="Runner Errors"
          description={`What the runner logged about itself, and what ${View === ExternalView ? "you can do" : "is being done"} about it.`}
        />
        <Button size="sm" variant="ghost" onClick={() => void load()}>
          <RefreshCw className="w-3.5 h-3.5 mr-1.5" />
          Refresh
        </Button>
      </div>
      {failed && (
        <StatusBanner status="error" data-ui-bridge-id="runner-errors.unreadable">
          <span className="text-sm">
            The list could not be read: {failed}.{list && " Below is what was read last."}
          </span>
        </StatusBanner>
      )}
      {!list && !failed && <p className="text-sm text-muted-foreground">Reading the list…</p>}
      {list && (
        <View
          // Opened at another error, it starts anew.
          key={wanted.times}
          list={list}
          now={now}
          banner={banner}
          apiBase={apiBase}
          web={web}
          onLog={onLog}
          reload={load}
          wanted={wanted.sig}
        />
      )}
    </div>
  );
}
