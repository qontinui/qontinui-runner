import { describe, expect, it } from "vitest";

import { AuthProbeLedger } from "./authProbeLedger";

describe("AuthProbeLedger", () => {
  it("accepts a late answer when nothing newer has settled", () => {
    const ledger = new AuthProbeLedger();
    const first = ledger.issue();
    ledger.issue();
    expect(ledger.accept(first)).toBe(true);
  });

  it("refuses an answer older than the one already applied", () => {
    const ledger = new AuthProbeLedger();
    const first = ledger.issue();
    const second = ledger.issue();
    expect(ledger.accept(second)).toBe(true);
    expect(ledger.accept(first)).toBe(false);
  });

  it("accepts the event and then the reply of one probe", () => {
    const ledger = new AuthProbeLedger();
    const id = ledger.issue();
    expect(ledger.accept(id)).toBe(true);
    expect(ledger.accept(id)).toBe(true);
  });

  it("refuses ids this page never issued", () => {
    const ledger = new AuthProbeLedger();
    ledger.issue();
    expect(ledger.accept(7)).toBe(false);
    expect(ledger.accept(0)).toBe(false);
  });

  it("supersedes outstanding probes on sign-out, but not later ones", () => {
    const ledger = new AuthProbeLedger();
    const before = ledger.issue();
    ledger.supersedeAll();
    expect(ledger.accept(before)).toBe(false);
    expect(ledger.accept(ledger.issue())).toBe(true);
  });
});
