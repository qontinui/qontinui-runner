/**
 * The daily cost query returns only days that had calls. On a time axis a day
 * without calls cost nothing, which is different from a day of unknown cost, so
 * the missing days are added as zeros before plotting or averaging.
 */

import type { DailyCostRow } from "./types";

const DAY_MS = 86_400_000;

function emptyDay(date: string): DailyCostRow {
  return {
    date,
    total_cost_usd: 0,
    unpriced_calls: 0,
    cost_provenance: { reported_rows: 0, estimated_rows: 0, unknown_rows: 0 },
    total_input_tokens: 0,
    total_output_tokens: 0,
    call_count: 0,
  };
}

/** Every day from the first row to the last, oldest first. Dates are `YYYY-MM-DD`. */
export function fillMissingDays(rows: DailyCostRow[]): DailyCostRow[] {
  const sorted = [...rows].sort((a, b) => a.date.localeCompare(b.date));
  const filled: DailyCostRow[] = [];
  for (const row of sorted) {
    const previous = filled.at(-1);
    if (previous) {
      for (let t = Date.parse(previous.date) + DAY_MS; t < Date.parse(row.date); t += DAY_MS) {
        filled.push(emptyDay(new Date(t).toISOString().slice(0, 10)));
      }
    }
    filled.push(row);
  }
  return filled;
}
