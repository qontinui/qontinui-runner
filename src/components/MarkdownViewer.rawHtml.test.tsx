import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";

import { MarkdownViewer } from "./MarkdownViewer";

/**
 * hast-util-raw reads parse5's private tokenizer state, so a parse5 bump that
 * leaves hast-util-raw behind drops the last word of raw HTML, or throws.
 * package.json overrides both together; these inputs fail when they drift.
 */
describe("MarkdownViewer raw HTML", () => {
  const render = (content: string) => renderToStaticMarkup(<MarkdownViewer content={content} />);

  it.each([
    ["an unclosed paragraph", "<p>Hello world", "Hello world"],
    [
      "an unclosed block before a paragraph",
      "<div>\nImportant: do not merge\n\nnext para",
      "Important: do not merge",
    ],
    ["text after a comment", "<!-- note --> Remember this step", "Remember this step"],
  ])("keeps the last word of %s", (_name, markdown, expected) => {
    expect(render(markdown)).toContain(expected);
  });

  it("renders Markdown inside a details block", () => {
    const html = render(
      "<details><summary>More</summary>\nbody text here\n\n**bold**\n\n</details>",
    );
    expect(html).toContain("body text here");
    expect(html).toContain("<strong>bold</strong>");
  });
});
