import { useEffect, useRef, useState, type ReactNode } from "react";
import { ChevronDown, ChevronRight, Copy, ExternalLink } from "lucide-react";
import { openUrl } from "@tauri-apps/plugin-opener";
import { writeClipboard } from "@/lib/clipboard";
import { cn } from "@/lib/utils";
import { Button, StatusDot } from "@/components/ui";
import {
  ago,
  dayOf,
  howOften,
  issueText,
  issueUrl,
  timeOf,
  type RunnerError,
  type RunnerErrorList,
  type Tone,
} from "./runnerErrorsHelpers";

const DOTS: Record<Tone, string> = {
  bad: "error",
  open: "warning",
  good: "success",
  quiet: "idle",
};

/** A link out of the runner's window. */
export function WebLink({ to, children }: { to: string; children: ReactNode }) {
  return (
    <button
      type="button"
      onClick={() => void openUrl(to)}
      className="inline-flex items-center gap-1 text-primary hover:underline text-left"
    >
      {children}
      <ExternalLink className="w-3 h-3 shrink-0" />
    </button>
  );
}

function CopySignature({ sig }: { sig: string }) {
  const [copied, setCopied] = useState(false);
  return (
    <button
      type="button"
      title={`Copy ${sig}`}
      onClick={() => void writeClipboard(sig).then(setCopied)}
      className="inline-flex items-center gap-1 font-mono hover:text-foreground"
    >
      {copied ? "copied" : sig.slice(0, 8)}
      <Copy className="w-3 h-3" />
    </button>
  );
}

interface RowProps {
  id: string;
  title: string;
  says: string;
  /** What became of the button that was pressed. */
  answer?: string;
  tone: Tone;
  errors: RunnerError[];
  list: RunnerErrorList;
  now: number;
  open: boolean;
  onToggle: () => void;
  /** The page was opened for it: it comes into view once. */
  scrollTo?: boolean;
  /** Buttons at the end of the row. */
  actions?: ReactNode;
  /** Shown below the row while it is open; not given when it stands beside the list. */
  children?: ReactNode;
}

export function RunnerErrorRow(props: RowProps) {
  const { id, title, says, tone, errors, list, now, open, onToggle, actions, children } = props;
  const place = useRef<HTMLLIElement>(null);
  const { scrollTo = false, answer } = props;
  useEffect(() => {
    if (scrollTo) place.current?.scrollIntoView?.({ block: "center" });
  }, [scrollTo]);
  const [error] = errors;
  const text = error.text.split("\n")[0];
  const Chevron = open ? ChevronDown : ChevronRight;
  return (
    <li
      ref={place}
      className={cn("rounded-lg bg-card/50", open && "ring-1 ring-border")}
      data-ui-bridge-id={`runner-errors.row.${id}`}
    >
      <div className="flex items-start gap-3 p-3">
        <button
          type="button"
          onClick={onToggle}
          aria-expanded={open}
          className="flex items-start gap-2 min-w-0 flex-1 text-left"
        >
          <Chevron className="w-4 h-4 mt-0.5 shrink-0 text-muted-foreground" />
          <StatusDot status={DOTS[tone]} className="mt-1.5 shrink-0" />
          <span className="min-w-0 flex-1 space-y-0.5">
            <span className="block text-sm font-medium">
              {title}
              {errors.length > 1 && (
                <span className="ml-2 text-xs font-normal text-muted-foreground">
                  {errors.length} messages
                </span>
              )}
            </span>
            {says && <span className="block text-xs">{says}</span>}
            {!title.endsWith(text) && (
              <span className="block truncate text-xs text-muted-foreground">{text}</span>
            )}
            {answer && (
              <span role="status" className="block text-sm font-medium">
                {answer}
              </span>
            )}
          </span>
        </button>
        <div className="flex flex-col items-end gap-1 shrink-0 text-xs text-muted-foreground">
          <span>{howOften(error, list, now)}</span>
          <CopySignature sig={error.sig} />
          {actions}
        </div>
      </div>
      {open && children && <div className="border-t border-border/50 p-3">{children}</div>}
    </li>
  );
}

function Fact({ name, children }: { name: string; children: ReactNode }) {
  return (
    <>
      <dt className="text-muted-foreground">{name}</dt>
      <dd className="min-w-0 break-words">{children}</dd>
    </>
  );
}

/** One error with everything the runner knows about it. */
export function RunnerErrorDetails({
  error,
  list,
  now,
  web,
}: {
  error: RunnerError;
  list: RunnerErrorList;
  now: number;
  /** The web console; `null`: this view has no links into it. */
  web: string | null;
}) {
  const { seen, answer } = error;
  const minute = (at: string) => Math.floor(Date.parse(at) / 60_000);
  const together = list.entries.filter(
    (other) => other.sig !== error.sig && minute(other.seen.last_seen) === minute(seen.last_seen),
  );
  const place = error.file
    ? `${error.file}${seen.line ? `:${seen.line}` : ""}`
    : (error.frames ?? []).join(", ");
  const report = list.coord?.status.errors?.find(({ sig }) => sig === error.sig)?.report_id;
  const finding = answer?.finding_id ?? report;
  return (
    <div className="space-y-3 text-xs" data-ui-bridge-id={`runner-errors.details.${error.sig}`}>
      <pre className="max-h-48 overflow-auto whitespace-pre-wrap break-words rounded-md bg-muted/30 p-2 font-mono">
        {error.text}
      </pre>
      <dl className="grid grid-cols-[max-content_1fr] gap-x-4 gap-y-1">
        <Fact name="Logged by">{error.target}</Fact>
        {place && <Fact name="Place in the source">{place}</Fact>}
        <Fact name="First seen">{timeOf(seen.first_seen, now)}</Fact>
        <Fact name="Last seen">
          {timeOf(seen.last_seen, now)} ({ago(seen.last_seen, now)})
        </Fact>
        <Fact name="How often">
          {seen.count}, on {seen.days.map((day) => dayOf(day, now)).join(", ")}
        </Fact>
        <Fact name="Version">
          {seen.build.version}, commit {seen.build.commit.slice(0, 9)}
        </Fact>
        {together.length > 0 && (
          <Fact name="In the same minute">
            {together.map((other) => other.text.split("\n")[0].slice(0, 120)).join(" · ")}
          </Fact>
        )}
        {answer?.cause && <Fact name="Cause">{answer.cause}</Fact>}
        {answer?.reason && <Fact name="Reason">{answer.reason}</Fact>}
      </dl>
      {web && (
        <div className="flex flex-wrap gap-x-4 gap-y-1">
          {finding && (
            <WebLink to={`${web}/admin/coord/findings?id=${finding}`}>
              {answer ? "The answer" : "The report"}
            </WebLink>
          )}
          {answer?.dossier && (
            <WebLink to={`${web}/admin/coord/dossiers?slug=${encodeURIComponent(answer.dossier)}`}>
              The dossier
            </WebLink>
          )}
          {answer?.plan && (
            <WebLink to={`${web}/admin/coord/work-units/${encodeURIComponent(answer.plan)}`}>
              The plan
            </WebLink>
          )}
          {answer?.repo && answer.pr && (
            <WebLink to={`https://github.com/${answer.repo}/pull/${answer.pr}`}>
              Pull request #{answer.pr}
            </WebLink>
          )}
        </div>
      )}
    </div>
  );
}

/** The exact text of a public issue, before the form is opened. */
export function PublicReport({
  error,
  os,
  onOpened,
  asked,
}: {
  error: RunnerError;
  os: string;
  onOpened: () => void;
  /** Every further time it is asked for, the button here gets the focus. */
  asked: number;
}) {
  const buttons = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (asked > 0) buttons.current?.querySelector("button")?.focus();
  }, [asked]);
  const [copied, setCopied] = useState(false);
  const text = issueText(error, os);
  const open = () => {
    void openUrl(issueUrl(error, os)).then(onOpened, (err) =>
      console.error("Failed to open the form for a GitHub issue:", err),
    );
  };
  return (
    <div className="space-y-2 text-xs">
      <p>
        GitHub issues are public. This text holds no words of the error and nothing about your
        files.
      </p>
      <pre className="whitespace-pre-wrap break-words rounded-md bg-muted/30 p-2 font-mono">
        {text}
      </pre>
      <div className="flex gap-2" ref={buttons}>
        <Button size="sm" onClick={open}>
          Report on GitHub
        </Button>
        <Button
          size="sm"
          variant="outline"
          onClick={() => void writeClipboard(text).then(setCopied)}
        >
          {copied ? "Copied" : "Copy report"}
        </Button>
      </div>
    </div>
  );
}
