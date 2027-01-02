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

  it("recognises its own tokens and not another page's", () => {
    const ledger = new AuthProbeLedger();
    const other = new AuthProbeLedger();
    const id = ledger.issue();
    expect(ledger.idFromToken(ledger.tokenFor(id))).toBe(id);
    expect(ledger.idFromToken(other.tokenFor(other.issue()))).toBeNull();
  });
});
