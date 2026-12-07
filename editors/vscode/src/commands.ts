import * as vscode from 'vscode';
import { DiffRenderer, resolveJumpTargetPosition } from './diffRenderer';
import {
  computeWordAcceptStep,
  patchRangeToVscode,
  TabdInlineCompletionProvider,
} from './inlineProvider';
import { PlanViewManager } from './planView';
import {
  fromLineCol,
  PlanActionKind,
  PlanId,
  StatusSnapshot,
  SuggestReason,
  SuggestRequestParams,
  SuggestResponse,
  toLineCol,
  WireSuggestion,
} from './protocol';
import { DocumentSyncTracker } from './sync';

export interface TabdController {
  getActiveSuggestion(): WireSuggestion | null;
  presentSuggestion(suggestion: WireSuggestion): Promise<void>;
  updateRemainingSuggestion(suggestion: WireSuggestion): Promise<void>;
  clearActiveSuggestion(reason?: string): Promise<void>;
  requestManualSuggest(params: SuggestRequestParams): Promise<SuggestResponse | null>;
  requestStatus(): Promise<StatusSnapshot | null>;
  promptConsent(): Promise<void>;
  sendPlanAction(planId: PlanId, action: PlanActionKind): void;
  getSyncTracker(): DocumentSyncTracker;
  getInlineProvider(): TabdInlineCompletionProvider;
  getDiffRenderer(): DiffRenderer;
  getPlanView(): PlanViewManager;
}

/**
 * Registers all VS Code user commands for Tabd (`accept`, `acceptWord`, `reject`,
 * `triggerManual` with 600ms double-press `demandWiden`, `acceptPlan`, `nextPlanStep`,
 * `showStatus`, and `approveConsent`).
 */
export function registerCommands(
  context: vscode.ExtensionContext,
  controller: TabdController,
): void {
  let lastManualTriggerMs = 0;

  context.subscriptions.push(
    vscode.commands.registerCommand('tabd.accept', async () => {
      await handleAccept(controller);
    }),

    vscode.commands.registerCommand('tabd.acceptWord', async () => {
      await handleAcceptWord(controller);
    }),

    vscode.commands.registerCommand('tabd.reject', async () => {
      await handleReject(controller);
    }),

    vscode.commands.registerCommand('tabd.triggerManual', async () => {
      const editor = vscode.window.activeTextEditor;
      if (!editor) {
        return;
      }

      const widenWindowMs = vscode.workspace
        .getConfiguration('tabd')
        .get<number>('demandWidenWindowMs', 600);
      const now = Date.now();
      const isDoublePress = now - lastManualTriggerMs <= widenWindowMs;
      const reason: SuggestReason = isDoublePress ? 'demandWiden' : 'manual';
      lastManualTriggerMs = isDoublePress ? 0 : now;

      const params: SuggestRequestParams = {
        uri: editor.document.uri.toString(),
        version: editor.document.version,
        cursor: toLineCol(editor.selection.active),
        reason,
        selection: editor.selection.isEmpty
          ? null
          : [toLineCol(editor.selection.start), toLineCol(editor.selection.end)],
      };

      const response = await controller.requestManualSuggest(params);
      if (response?.suggestion) {
        await controller.presentSuggestion(response.suggestion);
      } else if (response?.no_edit) {
        vscode.window.setStatusBarMessage(
          `Tabd (${reason === 'demandWiden' ? 'file' : 'local'}): No edit suggested`,
          2500,
        );
      }
    }),

    vscode.commands.registerCommand('tabd.acceptPlan', async () => {
      await controller.getPlanView().acceptRemainingWithGuard();
    }),

    vscode.commands.registerCommand('tabd.nextPlanStep', async () => {
      await controller.getPlanView().nextStep();
    }),

    vscode.commands.registerCommand('tabd.showStatus', async () => {
      await handleShowStatus(controller);
    }),

    vscode.commands.registerCommand('tabd.approveConsent', async () => {
      await controller.promptConsent();
    }),
  );
}

async function handleAccept(controller: TabdController): Promise<void> {
  const suggestion = controller.getActiveSuggestion();
  if (!suggestion) {
    return;
  }

  let editor = vscode.window.activeTextEditor;
  if (!editor || editor.document.uri.toString() !== suggestion.uri) {
    // Cross-file step: open target file first (step 1 of jump), then let second Tab apply.
    const doc = await vscode.workspace.openTextDocument(vscode.Uri.parse(suggestion.uri));
    editor = await vscode.window.showTextDocument(doc, { preview: false });
    await controller.presentSuggestion(suggestion);
    return;
  }

  // Two-step jump: first Tab jumps to target and reveals the edit; second Tab applies.
  if (suggestion.presentation === 'Jump' || suggestion.kind === 'Jump') {
    const targetPos = resolveJumpTargetPosition(editor.document, suggestion);
    if (targetPos) {
      const targetRange = new vscode.Range(targetPos, targetPos);
      editor.selection = new vscode.Selection(targetPos, targetPos);
      editor.revealRange(
        targetRange,
        vscode.TextEditorRevealType.InCenterIfOutsideViewport,
      );

      if (suggestion.patches.length === 0) {
        await controller.clearActiveSuggestion();
        controller
          .getInlineProvider()
          .recordAccepted(suggestion.id, editor.document.uri.toString(), editor.document.version);
        markPlanStepAcceptedIfNeeded(controller, suggestion);
        return;
      }

      const nextPresentation = choosePostJumpPresentation(suggestion, targetPos);
      const transitioned: WireSuggestion = {
        ...suggestion,
        kind: 'Edit',
        presentation: nextPresentation,
      };
      await controller.presentSuggestion(transitioned);
      return;
    }
  }

  if (suggestion.patches.length === 0) {
    await controller.clearActiveSuggestion();
    return;
  }

  const targetEditor = editor;
  const sync = controller.getSyncTracker();

  const applied = await sync.runInternalEdit(async () => {
    return targetEditor.edit(
      (editBuilder) => {
        for (const patch of suggestion.patches) {
          const range = patchRangeToVscode(targetEditor.document, patch.range);
          editBuilder.replace(range, patch.new_text);
        }
      },
      { undoStopBefore: true, undoStopAfter: true },
    );
  });

  if (!applied) {
    return;
  }

  if (suggestion.cursor_target) {
    const nextCursor = clampDocPosition(
      targetEditor.document,
      fromLineCol(suggestion.cursor_target),
    );
    targetEditor.selection = new vscode.Selection(nextCursor, nextCursor);
  }

  await controller.clearActiveSuggestion();
  controller
    .getInlineProvider()
    .recordAccepted(
      suggestion.id,
      targetEditor.document.uri.toString(),
      targetEditor.document.version,
    );
  markPlanStepAcceptedIfNeeded(controller, suggestion);
}

async function handleAcceptWord(controller: TabdController): Promise<void> {
  const suggestion = controller.getActiveSuggestion();
  const editor = vscode.window.activeTextEditor;
  if (!suggestion || !editor || editor.document.uri.toString() !== suggestion.uri) {
    return;
  }

  // If this is still a distant Jump hint, jump first before word-accepting.
  if (suggestion.presentation === 'Jump') {
    await handleAccept(controller);
    return;
  }

  const step = computeWordAcceptStep(suggestion);
  if (!step) {
    return;
  }

  const applied = await controller.getSyncTracker().runInternalEdit(async () => {
    return editor.edit(
      (editBuilder) => {
        const range = patchRangeToVscode(editor.document, step.editRange);
        editBuilder.replace(range, step.insertText);
      },
      { undoStopBefore: true, undoStopAfter: true },
    );
  });

  if (!applied) {
    return;
  }

  const nextCursor = clampDocPosition(editor.document, fromLineCol(step.cursorAfter));
  editor.selection = new vscode.Selection(nextCursor, nextCursor);

  if (step.remainingSuggestion) {
    controller
      .getInlineProvider()
      .recordPartiallyAccepted(suggestion.id, step.acceptedChars);
    await controller.updateRemainingSuggestion(step.remainingSuggestion);
  } else {
    await controller.clearActiveSuggestion();
    controller
      .getInlineProvider()
      .recordAccepted(
        suggestion.id,
        editor.document.uri.toString(),
        editor.document.version,
      );
    markPlanStepAcceptedIfNeeded(controller, suggestion);
  }
}

async function handleReject(controller: TabdController): Promise<void> {
  const suggestion = controller.getActiveSuggestion();
  if (!suggestion) {
    return;
  }

  await controller.clearActiveSuggestion('rejected');
  controller.getInlineProvider().recordRejected(suggestion.id);

  if (suggestion.plan_ref) {
    const [planId, stepIndex] = suggestion.plan_ref;
    controller.getPlanView().markStepStatus(planId, stepIndex, 'Rejected');
    controller.sendPlanAction(planId, 'rejectStep');
  }
}

async function handleShowStatus(controller: TabdController): Promise<void> {
  const status = await controller.requestStatus();
  if (!status) {
    void vscode.window.showInformationMessage(
      'Tabd: Language server is not running or did not return status.',
    );
    return;
  }

  const fast = status.fast_backend ?? null;
  const deep = status.deep_backend ?? null;
  const primary = fast ?? deep;
  const totalShown = status.cache_hits + status.total_requests;
  const cachePct =
    totalShown > 0 ? Math.round((status.cache_hits / totalShown) * 100) : 0;

  const lines: string[] = [
    `Fast Backend: ${fast ? `${fast.id} (${fast.endpoint})` : 'none'}`,
    `Deep Backend: ${deep ? `${deep.id} (${deep.endpoint})` : 'none'}`,
    `Trigger Preset: ${status.trigger_preset}`,
    `Mode: ${status.local_only ? 'Local-only' : 'Hosted allowed'}`,
    `Consent: ${status.local_only ? 'N/A (local)' : status.consent_approved ? 'Approved' : 'Pending approval'}`,
    `Cache Hits: ${status.cache_hits} / ${totalShown} (${cachePct}%)`,
    `Session Tokens: in=${status.total_input_tokens} (cached=${status.total_cached_input_tokens}), out=${status.total_output_tokens}`,
    `Session Spend: $${status.session_cost_usd.toFixed(4)} (cache savings: $${status.session_cache_savings_usd.toFixed(4)})`,
  ];

  if (primary?.quota) {
    const reqLimit = primary.quota.requests_per_hour_limit ?? '∞';
    const tokLimit = primary.quota.tokens_per_day_limit ?? '∞';
    lines.push(
      `Quota (${primary.id}): ${primary.quota.requests_in_last_hour}/${reqLimit} req/hr · ${primary.quota.tokens_today}/${tokLimit} tok/day${primary.quota.cache_only ? ' [CACHE-ONLY]' : ''}`,
    );
  }
  if (status.active_plan_id != null) {
    lines.push(`Active Plan: #${status.active_plan_id}`);
  }

  const actions: string[] = [];
  if (!status.local_only && !status.consent_approved) {
    actions.push('Approve Consent');
  }
  if (status.active_plan_id != null) {
    actions.push('Review Plan');
  }

  const titleLabel = primary ? primary.id : 'Ready';
  const selected = await vscode.window.showInformationMessage(
    `Tabd Status (${titleLabel})`,
    { modal: true, detail: lines.join('\n') },
    ...actions,
  );

  if (selected === 'Approve Consent') {
    await controller.promptConsent();
  } else if (selected === 'Review Plan') {
    await controller.getPlanView().acceptRemainingWithGuard();
  }
}

function choosePostJumpPresentation(
  suggestion: WireSuggestion,
  targetPos: vscode.Position,
): 'GhostText' | 'InlineDiff' {
  if (suggestion.patches.length !== 1) {
    return 'InlineDiff';
  }
  const patch = suggestion.patches[0];
  if (!patch) {
    return 'InlineDiff';
  }
  const isSingleLinePureInsert =
    patch.old_text.length === 0 &&
    !patch.new_text.includes('\n') &&
    patch.range[0].line === targetPos.line;
  return isSingleLinePureInsert ? 'GhostText' : 'InlineDiff';
}

function markPlanStepAcceptedIfNeeded(
  controller: TabdController,
  suggestion: WireSuggestion,
): void {
  if (!suggestion.plan_ref) {
    return;
  }
  const [planId, stepIndex] = suggestion.plan_ref;
  controller.getPlanView().markStepStatus(planId, stepIndex, 'Accepted');
  controller.sendPlanAction(planId, 'acceptStep');
}

function clampDocPosition(
  doc: vscode.TextDocument,
  pos: vscode.Position,
): vscode.Position {
  if (doc.lineCount === 0) {
    return new vscode.Position(0, 0);
  }
  const line = Math.max(0, Math.min(pos.line, doc.lineCount - 1));
  const maxCol = doc.lineAt(line).text.length;
  const col = Math.max(0, Math.min(pos.character, maxCol));
  return new vscode.Position(line, col);
}
