import * as vscode from 'vscode';
import {
  ClientOutcomeDto,
  fromLineCol,
  LineCol,
  SuggestionId,
  toVscodeRange,
  WirePatch,
  WireSuggestion,
} from './protocol';

export interface InlineProviderHooks {
  reportOutcome: (outcome: ClientOutcomeDto) => void;
  onCompletionMenuStateChanged?: (open: boolean) => void;
}

interface AcceptedRecord {
  suggestionId: SuggestionId;
  uri: string;
  postAcceptVersion: number;
  tsMs: number;
}

/**
 * Serves `GhostText` suggestions via `vscode.InlineCompletionItemProvider` and tracks
 * `Shown`, `Accepted`, `PartiallyAccepted`, and `UndoneAfterAccept` outcome signals.
 */
export class TabdInlineCompletionProvider
  implements vscode.InlineCompletionItemProvider, vscode.Disposable
{
  private activeGhost: WireSuggestion | null = null;
  private readonly reportedShownIds = new Set<SuggestionId>();
  private lastAccepted: AcceptedRecord | null = null;
  private readonly registration: vscode.Disposable;

  constructor(private readonly hooks: InlineProviderHooks) {
    this.registration = vscode.languages.registerInlineCompletionItemProvider(
      [{ scheme: 'file' }, { scheme: 'untitled' }],
      this,
    );
  }

  public setGhostSuggestion(suggestion: WireSuggestion | null): void {
    this.activeGhost =
      suggestion && suggestion.presentation === 'GhostText' ? suggestion : null;
  }

  public getGhostSuggestion(): WireSuggestion | null {
    return this.activeGhost;
  }

  public clear(uri?: string): void {
    if (!uri || this.activeGhost?.uri === uri) {
      this.activeGhost = null;
    }
  }

  public markShown(suggestionId: SuggestionId): void {
    if (this.reportedShownIds.has(suggestionId)) {
      return;
    }
    this.reportedShownIds.add(suggestionId);
    // Keep bounded memory for long sessions.
    if (this.reportedShownIds.size > 512) {
      const oldest = this.reportedShownIds.values().next().value;
      if (oldest !== undefined) {
        this.reportedShownIds.delete(oldest);
      }
    }
    this.hooks.reportOutcome({
      outcome: 'shown',
      suggestion_id: suggestionId,
      ts_ms: Date.now(),
    });
  }

  public recordAccepted(
    suggestionId: SuggestionId,
    uri: string,
    postAcceptVersion: number,
  ): void {
    this.lastAccepted = {
      suggestionId,
      uri,
      postAcceptVersion,
      tsMs: Date.now(),
    };
    this.hooks.reportOutcome({
      outcome: 'accepted',
      suggestion_id: suggestionId,
      ts_ms: Date.now(),
    });
  }

  public recordPartiallyAccepted(
    suggestionId: SuggestionId,
    acceptedChars: number,
  ): void {
    this.hooks.reportOutcome({
      outcome: 'partiallyAccepted',
      suggestion_id: suggestionId,
      accepted_chars: acceptedChars,
      ts_ms: Date.now(),
    });
  }

  public recordRejected(suggestionId: SuggestionId): void {
    this.hooks.reportOutcome({
      outcome: 'rejected',
      suggestion_id: suggestionId,
      ts_ms: Date.now(),
    });
  }

  /**
   * Checks whether a user Undo corresponds to the most recently accepted suggestion and,
   * if so, emits `Outcome::UndoneAfterAccept`.
   */
  public handleUndo(uri: string, _newVersion: number): void {
    if (!this.lastAccepted || this.lastAccepted.uri !== uri) {
      return;
    }
    // Undo immediately following an accept (within 60s) is attributed to UndoneAfterAccept.
    if (Date.now() - this.lastAccepted.tsMs <= 60_000) {
      const id = this.lastAccepted.suggestionId;
      this.lastAccepted = null;
      this.hooks.reportOutcome({
        outcome: 'undoneAfterAccept',
        suggestion_id: id,
        ts_ms: Date.now(),
      });
    }
  }

  public provideInlineCompletionItems(
    document: vscode.TextDocument,
    position: vscode.Position,
    context: vscode.InlineCompletionContext,
    token: vscode.CancellationToken,
  ): vscode.ProviderResult<vscode.InlineCompletionList> {
    this.hooks.onCompletionMenuStateChanged?.(context.selectedCompletionInfo !== undefined);

    if (token.isCancellationRequested) {
      return new vscode.InlineCompletionList([]);
    }

    const suggestion = this.activeGhost;
    if (!suggestion || suggestion.uri !== document.uri.toString()) {
      return new vscode.InlineCompletionList([]);
    }

    if (suggestion.patches.length === 0) {
      return new vscode.InlineCompletionList([]);
    }

    const items: vscode.InlineCompletionItem[] = [];
    for (const patch of suggestion.patches) {
      const range = clampPatchRange(document, toVscodeRange(patch.range));
      // VS Code inline completions require the item range to start on the cursor line
      // when replacing/inserting inline at the cursor.
      if (range.start.line === position.line || suggestion.patches.length === 1) {
        const effectiveRange =
          range.start.line === position.line
            ? range
            : new vscode.Range(position, position);
        items.push(new vscode.InlineCompletionItem(patch.new_text, effectiveRange));
      }
    }

    if (items.length > 0) {
      this.markShown(suggestion.id);
    }

    return new vscode.InlineCompletionList(items);
  }

  public dispose(): void {
    this.registration.dispose();
  }
}

export interface WordAcceptResult {
  editRange: [LineCol, LineCol];
  insertText: string;
  acceptedChars: number;
  cursorAfter: LineCol;
  remainingSuggestion: WireSuggestion | null;
}

/**
 * Computes one incremental word-accept step from the first remaining patch of `suggestion`.
 * Uses `patch.word_segments` when provided by `tabd`, falling back to token splitting.
 */
export function computeWordAcceptStep(
  suggestion: WireSuggestion,
): WordAcceptResult | null {
  const firstPatch = suggestion.patches[0];
  if (!firstPatch) {
    return null;
  }

  const segment = extractNextSegment(firstPatch);
  if (segment === null || segment.length === 0) {
    return null;
  }

  const start = firstPatch.range[0];
  const end = firstPatch.range[1];
  const cursorAfter = advanceLineCol(start, segment);

  const remainingNew = firstPatch.new_text.startsWith(segment)
    ? firstPatch.new_text.slice(segment.length)
    : firstPatch.new_text.slice(Math.min(segment.length, firstPatch.new_text.length));

  const remainingWordSegments =
    firstPatch.word_segments.length > 0
      ? firstPatch.word_segments.slice(1)
      : [];

  let editRange: [LineCol, LineCol];
  let remainingOld: string;
  let remainingStart: LineCol;
  let remainingEnd: LineCol;

  if (firstPatch.old_text.length === 0) {
    // Pure insertion: insert `segment` at `start`.
    editRange = [start, start];
    remainingOld = '';
    remainingStart = cursorAfter;
    remainingEnd = cursorAfter;
  } else if (firstPatch.old_text.startsWith(segment)) {
    // Prefix matches existing text: advance past it cleanly.
    editRange = [start, advanceLineCol(start, segment)];
    remainingOld = firstPatch.old_text.slice(segment.length);
    remainingStart = cursorAfter;
    remainingEnd = end;
  } else {
    // Replacement patch: replace `old_text` with `segment` on first word-accept, leaving
    // pure insertion for any subsequent segments.
    editRange = [start, end];
    remainingOld = '';
    remainingStart = cursorAfter;
    remainingEnd = cursorAfter;
  }

  const tailPatches = shiftPatchesAfterEdit(
    suggestion.patches.slice(1),
    editRange,
    segment,
  );

  const hasRemainingInFirst =
    remainingNew.length > 0 || remainingOld.length > 0 || remainingWordSegments.length > 0;

  const updatedPatches: WirePatch[] = hasRemainingInFirst
    ? [
        {
          range: [remainingStart, remainingEnd],
          old_text: remainingOld,
          new_text: remainingNew,
          word_segments: remainingWordSegments,
        },
        ...tailPatches,
      ]
    : tailPatches;

  const remainingSuggestion: WireSuggestion | null =
    updatedPatches.length > 0
      ? {
          ...suggestion,
          patches: updatedPatches,
        }
      : null;

  return {
    editRange,
    insertText: segment,
    acceptedChars: segment.length,
    cursorAfter,
    remainingSuggestion,
  };
}

function extractNextSegment(patch: WirePatch): string | null {
  const fromSegments = patch.word_segments[0];
  if (fromSegments !== undefined && fromSegments.length > 0) {
    return fromSegments;
  }
  if (patch.new_text.length === 0) {
    return null;
  }
  const match = /^(\s*\S+|\s+)/.exec(patch.new_text);
  return match?.[0] ?? patch.new_text;
}

export function advanceLineCol(start: LineCol, inserted: string): LineCol {
  const parts = inserted.split(/\r?\n/);
  if (parts.length <= 1) {
    return {
      line: start.line,
      col: start.col + inserted.length,
    };
  }
  const lastPart = parts[parts.length - 1] ?? '';
  return {
    line: start.line + parts.length - 1,
    col: lastPart.length,
  };
}

function shiftPatchesAfterEdit(
  patches: readonly WirePatch[],
  editRange: readonly [LineCol, LineCol],
  inserted: string,
): WirePatch[] {
  if (patches.length === 0) {
    return [];
  }
  const oldEnd = editRange[1];
  const newEnd = advanceLineCol(editRange[0], inserted);
  const lineDelta = newEnd.line - oldEnd.line;
  const colDeltaOnEndLine = newEnd.col - oldEnd.col;

  return patches.map((patch) => ({
    ...patch,
    range: [
      shiftLineCol(patch.range[0], oldEnd, lineDelta, colDeltaOnEndLine),
      shiftLineCol(patch.range[1], oldEnd, lineDelta, colDeltaOnEndLine),
    ],
  }));
}

function shiftLineCol(
  pos: LineCol,
  editOldEnd: LineCol,
  lineDelta: number,
  colDeltaOnEndLine: number,
): LineCol {
  if (pos.line < editOldEnd.line) {
    return pos;
  }
  if (pos.line === editOldEnd.line) {
    return {
      line: pos.line + lineDelta,
      col: Math.max(0, pos.col + colDeltaOnEndLine),
    };
  }
  return {
    line: pos.line + lineDelta,
    col: pos.col,
  };
}

function clampPatchRange(doc: vscode.TextDocument, range: vscode.Range): vscode.Range {
  if (doc.lineCount === 0) {
    return new vscode.Range(0, 0, 0, 0);
  }
  const clampPos = (p: vscode.Position): vscode.Position => {
    const line = Math.max(0, Math.min(p.line, doc.lineCount - 1));
    const maxCol = doc.lineAt(line).text.length;
    const col = Math.max(0, Math.min(p.character, maxCol));
    return new vscode.Position(line, col);
  };
  return new vscode.Range(clampPos(range.start), clampPos(range.end));
}

export function patchRangeToVscode(doc: vscode.TextDocument, range: readonly [LineCol, LineCol]): vscode.Range {
  return clampPatchRange(
    doc,
    new vscode.Range(fromLineCol(range[0]), fromLineCol(range[1])),
  );
}
