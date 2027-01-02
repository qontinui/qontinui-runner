import { init, Terminal, FitAddon } from "ghostty-web";
import type { ILink as GhosttyILink } from "ghostty-web";
import { Osc633Interceptor } from "./osc633-interceptor";
import type {
  IDisposable,
  ITerminalBackend,
  ITerminalLinkProvider,
  ITerminalTheme,
  ScrollbackRingWindow,
  TerminalBackendOptions,
} from "./types";
import { readLocalScrollbackRing } from "./localScrollbackRing";

/**
 * Terminal backend using ghostty-web (Ghostty's VT parser compiled to WASM).
 *
 * Key differences from XtermBackend:
 * - Requires async WASM init before terminal creation
 * - Uses Canvas 2D rendering (no WebGL/WebGPU)
 * - No parser hook API — uses Osc633Interceptor for shell integration
 * - No onBinary event — returns a no-op disposable
 * - registerLinkProvider returns void, not IDisposable
 */
export class GhosttyBackend implements ITerminalBackend {
  private readonly term: Terminal;
  private readonly fitAddon: FitAddon;
  private readonly oscInterceptor: Osc633Interceptor;
  private container: HTMLElement | null = null;

  /**
   * Use `GhosttyBackend.create()` instead of calling `new` directly.
   * The WASM module must be initialized before creating a Terminal.
   */
  private constructor(options: TerminalBackendOptions) {
    this.term = new Terminal({
      fontSize: options.fontSize,
      fontFamily: options.fontFamily,
      // ghostty-web does not support lineHeight — skip it
      scrollback: options.scrollback,
      cursorBlink: options.cursorBlink,
      cursorStyle: options.cursorStyle,
      theme: options.theme,
    });

    this.fitAddon = new FitAddon();
    this.term.loadAddon(this.fitAddon);
    this.oscInterceptor = new Osc633Interceptor();
  }

  /**
   * Async factory: initializes the WASM module, then creates the backend.
   */
  static async create(options: TerminalBackendOptions): Promise<GhosttyBackend> {
    await init();
    return new GhosttyBackend(options);
  }

  open(container: HTMLElement): void {
    this.container = container;
    this.term.open(container);
  }

  dispose(): void {
    this.oscInterceptor.dispose();
    this.term.dispose();
  }

  reset(): void {
    this.term.reset();
  }

  focus(): void {
    this.term.focus();
  }

  write(data: Uint8Array | string, onRendered?: () => void): void {
    // Scan for OSC 633 sequences BEFORE writing to the terminal.
    // The interceptor is read-only — it never modifies the data.
    this.oscInterceptor.scan(data);
    this.term.write(data);
    // ghostty-web's write has no async completion signal, so the chunk is
    // considered rendered as soon as the synchronous write returns. Fire the
    // render-completion callback immediately to keep the render-based ack
    // (see TerminalInstance) accounting consistent across backends.
    onRendered?.();
  }

  onData(cb: (data: string) => void): IDisposable {
    return this.term.onData(cb);
  }

  onBinary(_cb: (data: string) => void): IDisposable {
    // ghostty-web does not emit binary events.
    // Paste is handled by the custom key event handler in TerminalInstance,
    // so this is safe to no-op.
    return { dispose() {} };
  }

  get bracketedPasteMode(): boolean {
    // ghostty-web mirrors xterm's `modes` object on builds that expose it;
    // guard so a build without it degrades to unbracketed paste instead of
    // throwing.
    const t = this.term as unknown as { modes?: { bracketedPasteMode?: boolean } };
    return t.modes?.bracketedPasteMode ?? false;
  }

  getSelection(): string {
    return this.term.getSelection();
  }

  hasSelection(): boolean {
    return this.term.hasSelection();
  }

  clearSelection(): void {
    // Guard: degrade to a no-op on a ghostty-web build without clearSelection
    // rather than throwing (the right-click copy still lands; only the visual
    // deselect is skipped).
    const t = this.term as unknown as { clearSelection?: () => void };
    t.clearSelection?.();
  }

  onSelectionChange(cb: () => void): IDisposable {
    return this.term.onSelectionChange(cb);
  }

  getBufferLine(line: number): string | null {
    return this.term.buffer.active.getLine(line)?.translateToString(true) ?? null;
  }

  getBufferLength(): number {
    return this.term.buffer.active.length;
  }

  setScrollback(lines: number): void {
    // GhosttyBackend wraps an xterm Terminal too, so the same in-place trim
    // applies (see XtermBackend.setScrollback).
    this.term.options.scrollback = lines;
  }

  setFontSize(px: number): void {
    // ghostty-web is Canvas-only with no glyph texture atlas (so no
    // clearTextureAtlas equivalent is needed). Set the option best-effort;
    // guard so a build lacking it degrades to a no-op rather than throwing.
    const o = this.term.options as { fontSize?: number };
    o.fontSize = px;
  }

  setTheme(theme: ITerminalTheme): void {
    // Canvas-only renderer — no atlas to invalidate. Set the option
    // best-effort (see setFontSize).
    const o = this.term.options as { theme?: ITerminalTheme };
    o.theme = theme;
  }

  fit(): void {
    this.fitAddon.fit();
  }

  resize(cols: number, rows: number): void {
    this.term.resize(cols, rows);
  }

  get cols(): number {
    return this.term.cols;
  }

  get rows(): number {
    return this.term.rows;
  }

  get cursorRow(): number {
    return this.term.buffer.active.cursorY;
  }

  scrollToBottom(): void {
    this.term.scrollToBottom();
  }

  scrollLines(amount: number): void {
    // ghostty-web mirrors xterm's scroll API, but guard defensively so a
    // build lacking `scrollLines` degrades the Shift+wheel override to a
    // no-op instead of throwing.
    const t = this.term as unknown as { scrollLines?: (n: number) => void };
    t.scrollLines?.(amount);
  }

  scrollPages(pageCount: number): void {
    const t = this.term as unknown as { scrollPages?: (n: number) => void };
    t.scrollPages?.(pageCount);
  }

  scrollToTop(): void {
    const t = this.term as unknown as { scrollToTop?: () => void };
    t.scrollToTop?.();
  }

  // ghostty-web has no marker API — command navigation degrades to a no-op
  // (same posture as find below: the binding simply does nothing here).
  scrollToPreviousCommand(): void {}

  scrollToNextCommand(): void {}

  // ghostty-web has no search addon — find-in-terminal degrades to "no
  // matches" and the find bar simply shows 0 results on this backend.
  findNext(): boolean {
    return false;
  }

  findPrevious(): boolean {
    return false;
  }

  clearSearch(): void {
    // no-op — nothing was highlighted
  }

  onSearchResults(): IDisposable {
    return { dispose: () => {} };
  }

  attachCustomKeyEventHandler(handler: (event: KeyboardEvent) => boolean): void {
    this.term.attachCustomKeyEventHandler(handler);
  }

  registerLinkProvider(provider: ITerminalLinkProvider): IDisposable {
    // ghostty-web's registerLinkProvider returns void (not IDisposable).
    // ghostty-web's ILink.activate takes (event: MouseEvent) — no text param.
    // We adapt our ITerminalLinkProvider to ghostty-web's ILinkProvider.
    this.term.registerLinkProvider({
      provideLinks(y, callback) {
        provider.provideLinks(y, (links) => {
          if (!links) {
            callback(undefined);
            return;
          }
          const adapted: GhosttyILink[] = links.map((link) => ({
            text: link.text,
            range: link.range,
            activate(event: MouseEvent) {
              // ghostty-web passes only the event; we also pass the text
              // to match our ITerminalLink.activate signature
              link.activate(event, link.text);
            },
          }));
          callback(adapted);
        });
      },
    });
    // Return a no-op disposable since ghostty-web doesn't support unregistering
    return { dispose() {} };
  }

  onOsc633(cb: (data: string) => void): IDisposable {
    return this.oscInterceptor.onPayload(cb);
  }

  readScrollbackRing(terminalId: string): Promise<ScrollbackRingWindow | null> {
    // Same source as XtermBackend: the ring is the runner's, not the emulator's.
    return readLocalScrollbackRing(terminalId);
  }

  getInputElement(): HTMLTextAreaElement | null {
    return this.term.textarea ?? null;
  }

  getViewportElement(): HTMLElement | null {
    // ghostty-web renders to a canvas, not a scrollable viewport div.
    // Return the canvas element's parent for styling purposes.
    return this.container?.querySelector("canvas")?.parentElement ?? null;
  }
}
