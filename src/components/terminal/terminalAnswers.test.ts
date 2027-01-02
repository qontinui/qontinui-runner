/** Old output does not answer the terminal again; typed text always arrives. */

import { Terminal } from "@xterm/xterm";
import { describe, expect, it } from "vitest";
import { isTerminalAnswer, TerminalAnswers } from "./terminalAnswers";

describe("isTerminalAnswer", () => {
  // The cases of `is_terminal_control_response`'s tests in `session.rs`.
  it.each([
    "\x1b[I",
    "\x1b[O",
    "\x1b[?1;2c",
    "\x1b[>0;276;0c",
    "\x1b[=0c",
    "\x1b[0n",
    "\x1b[24;80R",
    "\x1b[?24;80;1R",
    "\x1b[?2004;1$y",
    "\x1b[12;2$y",
    "\x1b[8;50;200t",
    "\x1b[?1u",
    "\x1b[<35;10;5M",
    "\x1b[<51;10;5M\x1b[<35;11;5M",
    "\x1b]11;rgb:0000/0000/0000\x07",
    "\x1b]10;rgb:ffff/ffff/ffff\x1b\\",
    "\x1bP1$r0m\x1b\\",
    "\x1bP1+r544e=787465726d\x1b\\",
    "\x1b[?1;2c\x1b[I\x1b[24;80R\x1b]11;rgb:1/2/3\x07",
  ])("%j is one", (data) => expect(isTerminalAnswer(data)).toBe(true));

  it.each([
    "",
    "is",
    "\r",
    "\x1b",
    "\x1b[A",
    "\x1b[1;5C",
    "\x1b[15~",
    "\x1b[H",
    "\x1b[Z",
    "\x1b[200~is\x1b[201~",
    "\x1b[<0;10;5M",
    "\x1b[<0;10;5m",
    "\x1b[<32;10;5M",
    "\x1b[<64;10;5M",
    "\x1b[<35;10;5M\x1b[<0;10;5M",
    "\x1b[35;10;5M",
    "\x1b[5R",
    "\x1b[97;5u",
    "\x1b[2004y",
    "\x1bOP",
    "\x1b[I is",
    "\x1b[Iis",
    "\x1b[?1;2",
    "\x1b]11;rgb:0/0/0",
  ])("%j is typed", (data) => expect(isTerminalAnswer(data)).toBe(false));
});

describe("TerminalAnswers", () => {
  const encode = (text: string) => new TextEncoder().encode(text);

  /** A terminal whose program asks for its attributes, and what it receives. */
  function setUp() {
    const term = new Terminal({ allowProposedApi: true });
    const received: string[] = [];
    const reports: number[] = [];
    const answers: TerminalAnswers = new TerminalAnswers(() => {
      reports.push(answers.parsedThrough);
    });
    term.onData((data) => {
      if (!answers.drops(data)) received.push(data);
    });
    const parsed = () => new Promise<void>((resolve) => term.write("", resolve));
    return { term, answers, received, reports, parsed };
  }
  const QUESTION = "\x1b[c";
  const ANSWER = "\x1b[?1;2c";

  it("answers only what starts past the place a pane has parsed", async () => {
    const { term, answers, received, reports, parsed } = setUp();
    answers.parsedBefore(102);
    answers.writeOutput(term, encode(`${QUESTION}--${QUESTION}`), 97);
    await parsed();
    expect(received).toEqual([ANSWER]);
    expect(reports).toEqual([105]);
    // Written again, it is all old.
    answers.writeOutput(term, encode(`${QUESTION}--${QUESTION}`), 97);
    await parsed();
    expect(received).toEqual([ANSWER]);
    answers.writeNew(term, encode(QUESTION), 108);
    await parsed();
    expect(received).toEqual([ANSWER, ANSWER]);
    expect(reports).toEqual([105, 108]);
  });

  it("answers a question whose end is new", async () => {
    const { term, answers, received, parsed } = setUp();
    answers.parsedBefore(2);
    answers.writeOutput(term, encode(QUESTION), 0);
    await parsed();
    expect(received).toEqual([ANSWER]);
  });

  it("passes on what is typed while old output is parsed", async () => {
    const { term, answers, received, parsed } = setUp();
    term.parser.registerOscHandler(777, () => {
      term.input("y");
      return true;
    });
    answers.writeOld(term, `${QUESTION}\x1b]777;\x07${QUESTION}`);
    await parsed();
    expect(received).toEqual(["y"]);
  });
});
