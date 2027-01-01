/**
 * Finds a word in the texts of a source file that a person reads in the window.
 *
 * A text counts as read unless its place or its form says otherwise, so that a
 * new way to put words on the page is seen without a new rule here. Words that
 * come from elsewhere at run time (the runner, the fleet service) are out of reach.
 *
 * Imports `typescript`, a devDependency: for tests only.
 */

import ts from "typescript";

export interface VisibleText {
  line: number;
  /** The whole text, `${…}` for what is filled in. */
  text: string;
}

/** Attributes and keys whose text is read even when it is a single word. */
const READ_NAMES = new Set([
  "alt",
  "aria-description",
  "aria-label",
  "body",
  "cancelText",
  "confirmText",
  "description",
  "detail",
  "heading",
  "headline",
  "hint",
  "label",
  "message",
  "placeholder",
  "subtitle",
  "summary",
  "text",
  "title",
  "tooltip",
]);

const LOGGERS = new Set(["console", "log", "logger"]);

/** What stands in a text for the program and not for its reader. */
const NOT_WORDS = /`[^`]*`|https?:\/\/\S+|(?<![\w.])\/[\w-]+\/\S*/g;

/** The text of a node that holds one, without its parts that are code. */
function textOf(node: ts.Node): string | null {
  if (ts.isStringLiteralLike(node) || ts.isJsxText(node)) return node.text;
  if (!ts.isTemplateExpression(node)) return null;
  return node.head.text + node.templateSpans.map((span) => "${…}" + span.literal.text).join("");
}

/** `console.warn(…)`, `log.info(…)`: read by nobody in the window. */
function isLogCall(node: ts.Node): boolean {
  return (
    ts.isCallExpression(node) &&
    ts.isPropertyAccessExpression(node.expression) &&
    ts.isIdentifier(node.expression.expression) &&
    LOGGERS.has(node.expression.expression.text)
  );
}

/** Whether a single word there is read: as page content, or under such a name. */
function isReadPlace(node: ts.Node): boolean {
  if (ts.isJsxText(node)) return true;
  let at = node.parent;
  while (
    ts.isParenthesizedExpression(at) ||
    ts.isConditionalExpression(at) ||
    (ts.isBinaryExpression(at) && !isComparison(at))
  ) {
    at = at.parent;
  }
  if (ts.isJsxExpression(at)) {
    if (!ts.isJsxAttribute(at.parent)) return true;
    at = at.parent;
  }
  if (!ts.isJsxAttribute(at) && !ts.isPropertyAssignment(at)) return false;
  const { name } = at;
  return (ts.isIdentifier(name) || ts.isStringLiteral(name)) && READ_NAMES.has(name.text);
}

function isComparison(node: ts.BinaryExpression): boolean {
  return [
    ts.SyntaxKind.EqualsEqualsEqualsToken,
    ts.SyntaxKind.ExclamationEqualsEqualsToken,
    ts.SyntaxKind.EqualsEqualsToken,
    ts.SyntaxKind.ExclamationEqualsToken,
  ].includes(node.operatorToken.kind);
}

/** Every text of `source` that its reader sees and that has `word` in it, in any case. */
export function visibleTextsWith(word: string, source: string, fileName: string): VisibleText[] {
  const wanted = new RegExp(`\\b${word}\\b`, "i");
  if (!wanted.test(source)) return [];
  const file = ts.createSourceFile(fileName, source, ts.ScriptTarget.Latest, true);
  const found: VisibleText[] = [];

  const visit = (node: ts.Node): void => {
    if (isLogCall(node) || ts.isImportDeclaration(node) || ts.isTypeNode(node)) return;
    const text = textOf(node)?.replace(/\s+/g, " ").trim();
    if (text !== undefined && wanted.test(text.replace(NOT_WORDS, ""))) {
      if (text.includes(" ") || isReadPlace(node)) {
        const { line } = file.getLineAndCharacterOfPosition(node.getStart(file));
        found.push({ line: line + 1, text });
      }
    }
    ts.forEachChild(node, visit);
  };
  visit(file);
  return found;
}
