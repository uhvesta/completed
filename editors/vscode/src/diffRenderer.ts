import * as vscode from 'vscode';
import {
  formatSafetyFlagsMarkdown,
  formatSafetyFlagsSummary,
  fromLineCol,
  toVscodeRange,
  WirePatch,
  WireSuggestion,
} from './protocol';

/**
 * Renders non-ghost-text `WireSuggestion` visualizations (`InlineDiff`, `Jump`, and `SafetyFlag`
 * warnings) using VS Code `TextEditorDecorationType`s.
 */
export class DiffRenderer implements vscode.Disposable {
  private readonly deletionDecoration: vscode.TextEditorDecorationType;
  private readonly additionDecoration: vscode.TextEditorDecorationType;
  private readonly jumpTargetDecoration: vscode.TextEditorDecorationType;
  private readonly jumpCursorHintDecoration: vscode.TextEditorDecorationType;
  private readonly safetyDecoration: vscode.TextEditorDecorationType;

  constructor() {
    this.deletionDecoration = vscode.window.createTextEditorDecorationType({
      textDecoration: 'line-through',
      backgroundColor: new vscode.ThemeColor('diffEditor.removedTextBackground'),
      color: new vscode.ThemeColor('editorGhostText.foreground'),
      borderWidth: '1px',
      borderStyle: 'solid',
      borderColor: new vscode.ThemeColor('diffEditor.removedLineBackground'),
    });

    this.additionDecoration = vscode.window.createTextEditorDecorationType({
      after: {
        color: new vscode.ThemeColor('editorGhostText.foreground'),
        backgroundColor: new vscode.ThemeColor('diffEditor.insertedTextBackground'),
        margin: '0 0 0 4px',
        fontStyle: 'italic',
      },
    });

    this.jumpTargetDecoration = vscode.window.createTextEditorDecorationType({
      isWholeLine: true,
      backgroundColor: new vscode.ThemeColor('editor.findMatchHighlightBackground'),
      overviewRulerColor: new vscode.ThemeColor('editorInfo.foreground'),
      overviewRulerLane: vscode.OverviewRulerLane.Right,
      after: {
        color: new vscode.ThemeColor('editorInfo.foreground'),
        margin: '0 0 0 12px',
        fontStyle: 'italic',
      },
    });

    this.jumpCursorHintDecoration = vscode.window.createTextEditorDecorationType({
      after: {
        color: new vscode.ThemeColor('editorInfo.foreground'),
        margin: '0 0 0 12px',
        fontStyle: 'italic',
      },
    });

    this.safetyDecoration = vscode.window.createTextEditorDecorationType({
      borderWidth: '0 0 1px 0',
      borderStyle: 'wavy',
      borderColor: new vscode.ThemeColor('editorWarning.foreground'),
      overviewRulerColor: new vscode.ThemeColor('editorWarning.foreground'),
      overviewRulerLane: vscode.OverviewRulerLane.Right,
      after: {
        color: new vscode.ThemeColor('editorWarning.foreground'),
        margin: '0 0 0 8px',
        fontWeight: 'bold',
      },
    });
  }

  public render(editor: vscode.TextEditor, suggestion: WireSuggestion): void {
    this.clear(editor);

    const showInlineDiff = vscode.workspace
      .getConfiguration('tabd')
      .get<boolean>('showInlineDiff', true);

    if (suggestion.presentation === 'InlineDiff' && showInlineDiff) {
      this.renderInlineDiff(editor, suggestion);
    } else if (suggestion.presentation === 'Jump') {
      this.renderJump(editor, suggestion);
    }

    if (suggestion.safety_flags.length > 0) {
      this.renderSafetyFlags(editor, suggestion);
    }
  }

  public clear(editor?: vscode.TextEditor): void {
    const targets = editor ? [editor] : vscode.window.visibleTextEditors;
    for (const target of targets) {
      target.setDecorations(this.deletionDecoration, []);
      target.setDecorations(this.additionDecoration, []);
      target.setDecorations(this.jumpTargetDecoration, []);
      target.setDecorations(this.jumpCursorHintDecoration, []);
      target.setDecorations(this.safetyDecoration, []);
    }
  }

  public dispose(): void {
    this.deletionDecoration.dispose();
    this.additionDecoration.dispose();
    this.jumpTargetDecoration.dispose();
    this.jumpCursorHintDecoration.dispose();
    this.safetyDecoration.dispose();
  }

  private renderInlineDiff(editor: vscode.TextEditor, suggestion: WireSuggestion): void {
    const deletions: vscode.DecorationOptions[] = [];
    const additions: vscode.DecorationOptions[] = [];

    for (const patch of suggestion.patches) {
      const range = clampRange(editor.document, toVscodeRange(patch.range));
      const hover = buildPatchHover(patch, suggestion);

      if (patch.old_text.length > 0 && !range.isEmpty) {
        deletions.push({
          range,
          hoverMessage: hover,
        });
      }

      if (patch.new_text.length > 0) {
        const anchorPos = range.end;
        const anchorRange = new vscode.Range(anchorPos, anchorPos);
        const inlinePreview = formatInlineAdditionPreview(patch.new_text);

        additions.push({
          range: anchorRange,
          hoverMessage: hover,
          renderOptions: {
            after: {
              contentText: inlinePreview,
            },
          },
        });
      }
    }

    editor.setDecorations(this.deletionDecoration, deletions);
    editor.setDecorations(this.additionDecoration, additions);
  }

  private renderJump(editor: vscode.TextEditor, suggestion: WireSuggestion): void {
    const targetPos = resolveJumpTargetPosition(editor.document, suggestion);
    if (!targetPos) {
      return;
    }

    const clampedTarget = clampPosition(editor.document, targetPos);
    const targetLineRange = editor.document.lineAt(clampedTarget.line).range;
    const planLabel = suggestion.plan_ref
      ? ` [Plan ${suggestion.plan_ref[1] + 1}/${suggestion.plan_ref[2]}]`
      : '';
    const actionLabel =
      suggestion.patches.length > 0
        ? `↳ Tab: jump to L${clampedTarget.line + 1}${planLabel}`
        : `↳ Tab: jump here${planLabel}`;

    const hover = new vscode.MarkdownString();
    hover.isTrusted = false;
    hover.appendMarkdown(
      `**Tabd Jump Suggestion** (Line ${clampedTarget.line + 1})${planLabel}\n\n`,
    );
    hover.appendMarkdown(
      suggestion.patches.length > 0
        ? 'Press `Tab` once to jump to this location and preview the edit; press `Tab` again to apply.'
        : 'Press `Tab` to jump to this location.',
    );

    editor.setDecorations(this.jumpTargetDecoration, [
      {
        range: targetLineRange,
        hoverMessage: hover,
        renderOptions: {
          after: {
            contentText:
              suggestion.patches.length > 0
                ? ` ↳ Tab: jump & edit here${planLabel}`
                : ` ↳ Tab: jump here${planLabel}`,
          },
        },
      },
    ]);

    const cursorLine = editor.selection.active.line;
    if (cursorLine !== clampedTarget.line) {
      const cursorLineRange = editor.document.lineAt(cursorLine).range;
      editor.setDecorations(this.jumpCursorHintDecoration, [
        {
          range: new vscode.Range(cursorLineRange.end, cursorLineRange.end),
          hoverMessage: hover,
          renderOptions: {
            after: {
              contentText: ` ${actionLabel}`,
            },
          },
        },
      ]);
    }
  }

  private renderSafetyFlags(editor: vscode.TextEditor, suggestion: WireSuggestion): void {
    const summary = formatSafetyFlagsSummary(suggestion.safety_flags);
    const hover = formatSafetyFlagsMarkdown(suggestion.safety_flags);
    const targetRanges = collectSafetyRanges(editor.document, suggestion);

    const options: vscode.DecorationOptions[] = targetRanges.map((range, idx) => {
      const option: vscode.DecorationOptions = {
        range,
        hoverMessage: hover,
      };
      if (idx === 0) {
        option.renderOptions = {
          after: {
            contentText: ` ⚠ Safety: ${summary}`,
          },
        };
      }
      return option;
    });

    editor.setDecorations(this.safetyDecoration, options);
  }
}

export function resolveJumpTargetPosition(
  doc: vscode.TextDocument,
  suggestion: WireSuggestion,
): vscode.Position | null {
  if (suggestion.cursor_target) {
    return clampPosition(doc, fromLineCol(suggestion.cursor_target));
  }
  const firstPatch = suggestion.patches[0];
  if (firstPatch) {
    return clampPosition(doc, fromLineCol(firstPatch.range[0]));
  }
  return null;
}

function collectSafetyRanges(
  doc: vscode.TextDocument,
  suggestion: WireSuggestion,
): vscode.Range[] {
  if (suggestion.patches.length > 0) {
    return suggestion.patches.map((patch) => {
      const r = clampRange(doc, toVscodeRange(patch.range));
      return r.isEmpty ? doc.lineAt(r.start.line).range : r;
    });
  }
  const jumpPos = resolveJumpTargetPosition(doc, suggestion);
  if (jumpPos) {
    return [doc.lineAt(jumpPos.line).range];
  }
  return [doc.lineAt(0).range];
}

function clampPosition(doc: vscode.TextDocument, pos: vscode.Position): vscode.Position {
  if (doc.lineCount === 0) {
    return new vscode.Position(0, 0);
  }
  const line = Math.max(0, Math.min(pos.line, doc.lineCount - 1));
  const lineLen = doc.lineAt(line).text.length;
  const col = Math.max(0, Math.min(pos.character, lineLen));
  return new vscode.Position(line, col);
}

function clampRange(doc: vscode.TextDocument, range: vscode.Range): vscode.Range {
  return new vscode.Range(clampPosition(doc, range.start), clampPosition(doc, range.end));
}

function formatInlineAdditionPreview(newText: string): string {
  const lines = newText.split(/\r?\n/);
  const firstLine = lines[0] ?? '';
  const trimmedFirst =
    firstLine.length > 80 ? `${firstLine.slice(0, 77)}...` : firstLine;
  if (lines.length <= 1) {
    return `+ ${trimmedFirst}`;
  }
  const extraCount = lines.length - 1;
  return trimmedFirst.length > 0
    ? `+ ${trimmedFirst} (⏎ +${extraCount} line${extraCount === 1 ? '' : 's'})`
    : `+ (⏎ +${extraCount} line${extraCount === 1 ? '' : 's'})`;
}

function buildPatchHover(
  patch: WirePatch,
  suggestion: WireSuggestion,
): vscode.MarkdownString {
  const md = new vscode.MarkdownString();
  md.isTrusted = false;

  const metaParts: string[] = [
    `Tier: ${suggestion.tier}`,
    `Origin: ${suggestion.origin}`,
  ];
  if (suggestion.plan_ref) {
    metaParts.push(`Plan ${suggestion.plan_ref[1] + 1}/${suggestion.plan_ref[2]}`);
  }
  md.appendMarkdown(`**Tabd Suggested Edit** (${metaParts.join(' · ')})\n\n`);

  const diffLines: string[] = [];
  if (patch.old_text.length > 0) {
    for (const line of patch.old_text.split(/\r?\n/)) {
      diffLines.push(`- ${line}`);
    }
  }
  if (patch.new_text.length > 0) {
    for (const line of patch.new_text.split(/\r?\n/)) {
      diffLines.push(`+ ${line}`);
    }
  }
  md.appendCodeblock(diffLines.join('\n'), 'diff');
  md.appendMarkdown('\n`Tab` to accept · `Ctrl/Cmd+Right` for next word · `Esc` to reject');

  if (suggestion.safety_flags.length > 0) {
    md.appendMarkdown('\n\n---\n\n');
    const safetyMd = formatSafetyFlagsMarkdown(suggestion.safety_flags);
    md.appendMarkdown(safetyMd.value);
  }

  return md;
}
