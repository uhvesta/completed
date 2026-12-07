import * as vscode from 'vscode';
import {
  EditClassificationSource,
  LineCol,
  LspClientSignal,
  toLineCol,
} from './protocol';

export interface LspDiagnosticDto {
  range: {
    start: { line: number; character: number };
    end: { line: number; character: number };
  };
  severity: number;
  code?: string | number;
  source?: string;
  message: string;
}

export interface PublishDiagnosticsParams {
  uri: string;
  version?: number;
  diagnostics: LspDiagnosticDto[];
}

export interface SyncTransport {
  sendContextSignal(signal: LspClientSignal): void;
  sendDiagnostics(params: PublishDiagnosticsParams): void;
}

export interface SyncHooks {
  onUndoDetected?: (uri: string, version: number) => void;
  onUserDocumentEdited?: (uri: string, version: number) => void;
  onActiveEditorChanged?: (editor: vscode.TextEditor | undefined) => void;
  onSelectionMoved?: (editor: vscode.TextEditor) => void;
}

const AUTO_CLOSE_PAIRS: ReadonlyMap<string, string> = new Map([
  ['(', ')'],
  ['[', ']'],
  ['{', '}'],
  ['"', '"'],
  ["'", "'"],
  ['`', '`'],
]);

const TRACKED_SCHEMES: ReadonlySet<string> = new Set(['file', 'untitled']);

interface PendingOpenDelimiter {
  uri: string;
  openChar: string;
  closeChar: string;
  openPos: vscode.Position;
  tsMs: number;
}

/**
 * Tracks editor focus, selections/multi-cursor count, visible ranges, undo/redo/external
 * edit classification, auto-closed bracket/quote heuristics, and diagnostics forwarding.
 */
export class DocumentSyncTracker implements vscode.Disposable {
  private readonly disposables: vscode.Disposable[] = [];
  private readonly savingUris = new Set<string>();
  private internalEditDepth = 0;
  private completionMenuOpen = false;
  private windowFocused = vscode.window.state.focused;
  private pendingOpen: PendingOpenDelimiter | null = null;
  private visibleRangeTimer: ReturnType<typeof setTimeout> | undefined;
  private lastContextKeyByUri = new Map<string, string>();

  constructor(
    private readonly transport: SyncTransport,
    private readonly hooks: SyncHooks = {},
  ) {
    this.disposables.push(
      vscode.window.onDidChangeActiveTextEditor((editor) => {
        this.pendingOpen = null;
        this.hooks.onActiveEditorChanged?.(editor);
        if (editor && isTrackedDocument(editor.document)) {
          this.emitContextUpdate(editor, true);
        }
      }),
      vscode.window.onDidChangeWindowState((state) => {
        this.windowFocused = state.focused;
        const active = vscode.window.activeTextEditor;
        if (active && isTrackedDocument(active.document)) {
          this.emitContextUpdate(active, true);
        }
      }),
      vscode.window.onDidChangeTextEditorSelection((event) => {
        if (!isTrackedDocument(event.textEditor.document)) {
          return;
        }
        this.hooks.onSelectionMoved?.(event.textEditor);
        this.emitContextUpdate(event.textEditor, false);
      }),
      vscode.window.onDidChangeTextEditorVisibleRanges((event) => {
        if (!isTrackedDocument(event.textEditor.document)) {
          return;
        }
        this.scheduleVisibleRangeSync(event.textEditor);
      }),
      vscode.workspace.onWillSaveTextDocument((event) => {
        if (isTrackedDocument(event.document)) {
          this.savingUris.add(event.document.uri.toString());
        }
      }),
      vscode.workspace.onDidSaveTextDocument((document) => {
        this.savingUris.delete(document.uri.toString());
      }),
      vscode.workspace.onDidCloseTextDocument((document) => {
        const uri = document.uri.toString();
        this.savingUris.delete(uri);
        this.lastContextKeyByUri.delete(uri);
        if (this.pendingOpen?.uri === uri) {
          this.pendingOpen = null;
        }
      }),
      vscode.workspace.onDidChangeTextDocument((event) => {
        this.handleDocumentChange(event);
      }),
      vscode.languages.onDidChangeDiagnostics((event) => {
        this.forwardDiagnostics(event.uris);
      }),
    );
  }

  /**
   * Executes an editor mutation applied by Tabd itself so it is not misclassified as
   * user auto-close input or external modification.
   */
  public async runInternalEdit<T>(fn: () => Promise<T>): Promise<T> {
    this.internalEditDepth += 1;
    try {
      return await fn();
    } finally {
      this.internalEditDepth = Math.max(0, this.internalEditDepth - 1);
    }
  }

  public setCompletionMenuOpen(open: boolean): void {
    if (this.completionMenuOpen === open) {
      return;
    }
    this.completionMenuOpen = open;
    const active = vscode.window.activeTextEditor;
    if (active && isTrackedDocument(active.document)) {
      this.emitContextUpdate(active, true);
    }
  }

  public syncActiveEditorNow(): void {
    const active = vscode.window.activeTextEditor;
    if (active && isTrackedDocument(active.document)) {
      this.emitContextUpdate(active, true);
    }
  }

  public dispose(): void {
    if (this.visibleRangeTimer !== undefined) {
      clearTimeout(this.visibleRangeTimer);
      this.visibleRangeTimer = undefined;
    }
    for (const d of this.disposables) {
      d.dispose();
    }
    this.disposables.length = 0;
  }

  private scheduleVisibleRangeSync(editor: vscode.TextEditor): void {
    if (this.visibleRangeTimer !== undefined) {
      clearTimeout(this.visibleRangeTimer);
    }
    this.visibleRangeTimer = setTimeout(() => {
      this.visibleRangeTimer = undefined;
      if (vscode.window.activeTextEditor === editor && isTrackedDocument(editor.document)) {
        this.emitContextUpdate(editor, false);
      }
    }, 40);
  }

  private emitContextUpdate(editor: vscode.TextEditor, force: boolean): void {
    const doc = editor.document;
    const uri = doc.uri.toString();
    const primary = editor.selection;
    const cursor: LineCol = toLineCol(primary.active);
    const selection: [LineCol, LineCol] | null = primary.isEmpty
      ? null
      : [toLineCol(primary.start), toLineCol(primary.end)];

    let visibleRange: [LineCol, LineCol] | null = null;
    if (editor.visibleRanges.length > 0) {
      const first = editor.visibleRanges[0];
      const last = editor.visibleRanges[editor.visibleRanges.length - 1];
      if (first && last) {
        visibleRange = [toLineCol(first.start), toLineCol(last.end)];
      }
    }

    const signal: LspClientSignal = {
      type: 'contextUpdate',
      uri,
      cursor,
      selection,
      visible_range: visibleRange,
      multi_cursor_count: editor.selections.length,
      completion_menu_open: this.completionMenuOpen,
      focused: this.windowFocused && vscode.window.activeTextEditor === editor,
      mode: null,
    };

    const key = JSON.stringify(signal);
    if (!force && this.lastContextKeyByUri.get(uri) === key) {
      return;
    }
    this.lastContextKeyByUri.set(uri, key);
    this.transport.sendContextSignal(signal);
  }

  private handleDocumentChange(event: vscode.TextDocumentChangeEvent): void {
    const doc = event.document;
    if (!isTrackedDocument(doc) || event.contentChanges.length === 0) {
      return;
    }

    const uri = doc.uri.toString();

    if (this.internalEditDepth > 0) {
      return;
    }

    if (event.reason === vscode.TextDocumentChangeReason.Undo) {
      this.pendingOpen = null;
      this.emitEditClassification(uri, doc.version, 'undo');
      this.hooks.onUndoDetected?.(uri, doc.version);
      return;
    }

    if (event.reason === vscode.TextDocumentChangeReason.Redo) {
      this.pendingOpen = null;
      this.emitEditClassification(uri, doc.version, 'redo');
      return;
    }

    const activeEditor = vscode.window.activeTextEditor;
    const isActiveDoc = activeEditor?.document.uri.toString() === uri;

    if (this.savingUris.has(uri) || !isActiveDoc) {
      this.pendingOpen = null;
      this.emitEditClassification(uri, doc.version, 'external');
      return;
    }

    const autoCloseEnabled = vscode.workspace
      .getConfiguration('tabd')
      .get<boolean>('autoCloseHeuristic', true);

    if (autoCloseEnabled && activeEditor) {
      const autoInserted = this.detectAutoClosedDelimiter(event, activeEditor);
      if (autoInserted) {
        this.transport.sendContextSignal(autoInserted);
      }
    }

    this.hooks.onUserDocumentEdited?.(uri, doc.version);
  }

  private emitEditClassification(
    uri: string,
    version: number,
    source: EditClassificationSource,
  ): void {
    this.transport.sendContextSignal({
      type: 'editClassification',
      uri,
      version,
      source,
    });
  }

  /**
   * Detects VS Code auto-closing brackets/quotes (`()`, `[]`, `{}`, `""`, `''`, `` `` ``)
   * whether delivered as a single 2-char insertion, two simultaneous insertions, or two rapid
   * sequential insertions, returning an `EditorInsertedText` signal for the closing delimiter.
   */
  private detectAutoClosedDelimiter(
    event: vscode.TextDocumentChangeEvent,
    editor: vscode.TextEditor,
  ): LspClientSignal | null {
    const uri = event.document.uri.toString();
    const version = event.document.version;
    const now = Date.now();
    const changes = event.contentChanges;
    const primaryCursor = editor.selection.active;

    // Pattern 1: single 2-character change inserting `<open><close>` with cursor placed between.
    if (changes.length === 1) {
      const ch = changes[0];
      if (!ch) {
        return null;
      }

      if (ch.rangeLength === 0 && ch.text.length === 2) {
        const openChar = ch.text[0];
        const closeChar = ch.text[1];
        if (openChar && closeChar && AUTO_CLOSE_PAIRS.get(openChar) === closeChar) {
          const expectedCursor = new vscode.Position(
            ch.range.start.line,
            ch.range.start.character + 1,
          );
          if (primaryCursor.isEqual(expectedCursor)) {
            this.pendingOpen = null;
            const cursorAfter = toLineCol(expectedCursor);
            return {
              type: 'editorInsertedText',
              uri,
              version,
              range: [cursorAfter, cursorAfter],
              text: closeChar,
              cursor_after: cursorAfter,
            };
          }
        }
      }

      // Pattern 3: sequential two-step insert (open char followed within 60ms by close char).
      if (ch.rangeLength === 0 && ch.text.length === 1) {
        const inserted = ch.text;
        if (
          this.pendingOpen &&
          this.pendingOpen.uri === uri &&
          now - this.pendingOpen.tsMs <= 60 &&
          inserted === this.pendingOpen.closeChar
        ) {
          const expectedCursor = new vscode.Position(
            this.pendingOpen.openPos.line,
            this.pendingOpen.openPos.character + 1,
          );
          this.pendingOpen = null;
          if (ch.range.start.isEqual(expectedCursor) && primaryCursor.isEqual(expectedCursor)) {
            const cursorAfter = toLineCol(expectedCursor);
            return {
              type: 'editorInsertedText',
              uri,
              version,
              range: [cursorAfter, cursorAfter],
              text: inserted,
              cursor_after: cursorAfter,
            };
          }
        }

        const expectedClose = AUTO_CLOSE_PAIRS.get(inserted);
        if (expectedClose) {
          this.pendingOpen = {
            uri,
            openChar: inserted,
            closeChar: expectedClose,
            openPos: ch.range.start,
            tsMs: now,
          };
          return null;
        }
      }

      this.pendingOpen = null;
      return null;
    }

    // Pattern 2: two simultaneous single-character insertions in one TextDocumentChangeEvent.
    if (changes.length === 2) {
      this.pendingOpen = null;
      const first = changes[0];
      const second = changes[1];
      if (!first || !second) {
        return null;
      }

      if (
        first.rangeLength === 0 &&
        second.rangeLength === 0 &&
        first.text.length === 1 &&
        second.text.length === 1
      ) {
        const ordered =
          first.range.start.compareTo(second.range.start) <= 0
            ? { open: first, close: second }
            : { open: second, close: first };
        const expectedClose = AUTO_CLOSE_PAIRS.get(ordered.open.text);
        if (expectedClose && ordered.close.text === expectedClose) {
          const expectedCursor = new vscode.Position(
            ordered.open.range.start.line,
            ordered.open.range.start.character + 1,
          );
          if (primaryCursor.isEqual(expectedCursor)) {
            const cursorAfter = toLineCol(expectedCursor);
            return {
              type: 'editorInsertedText',
              uri,
              version,
              range: [cursorAfter, cursorAfter],
              text: expectedClose,
              cursor_after: cursorAfter,
            };
          }
        }
      }
    } else {
      this.pendingOpen = null;
    }

    return null;
  }

  private forwardDiagnostics(uris: readonly vscode.Uri[]): void {
    const openDocsByUri = new Map<string, vscode.TextDocument>();
    for (const doc of vscode.workspace.textDocuments) {
      if (isTrackedDocument(doc)) {
        openDocsByUri.set(doc.uri.toString(), doc);
      }
    }

    for (const uri of uris) {
      if (!TRACKED_SCHEMES.has(uri.scheme)) {
        continue;
      }
      const key = uri.toString();
      const doc = openDocsByUri.get(key);
      if (!doc) {
        continue;
      }

      const rawDiagnostics = vscode.languages.getDiagnostics(uri);
      const diagnostics: LspDiagnosticDto[] = rawDiagnostics.map((d) => ({
        range: {
          start: { line: d.range.start.line, character: d.range.start.character },
          end: { line: d.range.end.line, character: d.range.end.character },
        },
        severity: mapDiagnosticSeverity(d.severity),
        code: extractDiagnosticCode(d.code),
        source: d.source,
        message: d.message,
      }));

      this.transport.sendDiagnostics({
        uri: key,
        version: doc.version,
        diagnostics,
      });
    }
  }
}

function isTrackedDocument(doc: vscode.TextDocument): boolean {
  return TRACKED_SCHEMES.has(doc.uri.scheme);
}

function mapDiagnosticSeverity(severity: vscode.DiagnosticSeverity): number {
  switch (severity) {
    case vscode.DiagnosticSeverity.Error:
      return 1;
    case vscode.DiagnosticSeverity.Warning:
      return 2;
    case vscode.DiagnosticSeverity.Information:
      return 3;
    case vscode.DiagnosticSeverity.Hint:
      return 4;
    default:
      return 1;
  }
}

function extractDiagnosticCode(
  code: string | number | { value: string | number; target: vscode.Uri } | undefined,
): string | number | undefined {
  if (code === undefined) {
    return undefined;
  }
  if (typeof code === 'string' || typeof code === 'number') {
    return code;
  }
  return code.value;
}
