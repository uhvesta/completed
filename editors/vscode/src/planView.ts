import * as path from 'path';
import * as vscode from 'vscode';
import {
  applyWirePatchesToText,
  describeSafetyFlag,
  formatSafetyFlagsSummary,
  PlanActionKind,
  PlanId,
  SafetyFlag,
  WirePlan,
  WirePlanStep,
  WireSuggestion,
} from './protocol';

export const PLAN_DIFF_SCHEME = 'tabd-plan-diff';

export interface PlanViewHooks {
  sendPlanAction: (planId: PlanId, action: PlanActionKind) => void;
  presentStepSuggestion: (suggestion: WireSuggestion) => Promise<void>;
  onPlanStateChanged: (plan: WirePlan | null) => void;
}

/**
 * Manages active `WirePlan` state, step navigation, `vscode.diff` virtual previews for
 * cross-file steps, and the mandatory diff-review guard prior to bulk `acceptPlan`.
 */
export class PlanViewManager
  implements vscode.TextDocumentContentProvider, vscode.Disposable
{
  private activePlan: WirePlan | null = null;
  private readonly plansById = new Map<PlanId, WirePlan>();
  private readonly reviewedStepsByPlan = new Map<PlanId, Set<number>>();
  private readonly onDidChangeEmitter = new vscode.EventEmitter<vscode.Uri>();
  private readonly registration: vscode.Disposable;

  public readonly onDidChange = this.onDidChangeEmitter.event;

  constructor(private readonly hooks: PlanViewHooks) {
    this.registration = vscode.workspace.registerTextDocumentContentProvider(
      PLAN_DIFF_SCHEME,
      this,
    );
  }

  public setPlan(plan: WirePlan | null): void {
    this.activePlan = plan;
    if (plan) {
      this.plansById.set(plan.id, plan);
      if (!this.reviewedStepsByPlan.has(plan.id)) {
        this.reviewedStepsByPlan.set(plan.id, new Set());
      }
      this.firePlanUrisChanged(plan);
    }
    this.hooks.onPlanStateChanged(plan);
  }

  public getPlan(): WirePlan | null {
    return this.activePlan;
  }

  public getRemainingSteps(plan: WirePlan | null = this.activePlan): WirePlanStep[] {
    if (!plan) {
      return [];
    }
    return plan.steps.filter(
      (step) => step.status === 'Pending' || step.status === 'Active',
    );
  }

  public hasActivePlan(): boolean {
    return this.getRemainingSteps(this.activePlan).length > 0;
  }

  public markStepStatus(planId: PlanId, stepIndex: number, status: WirePlanStep['status']): void {
    const plan = this.plansById.get(planId);
    if (!plan) {
      return;
    }
    const step = plan.steps.find((s) => s.step_index === stepIndex);
    if (step) {
      step.status = status;
    }
    if (this.activePlan?.id === planId) {
      this.firePlanUrisChanged(plan);
      this.hooks.onPlanStateChanged(this.hasActivePlan() ? plan : null);
    }
  }

  /**
   * Advances to and previews the next remaining step in the active plan.
   */
  public async nextStep(): Promise<void> {
    const plan = this.activePlan;
    const remaining = this.getRemainingSteps(plan);
    if (!plan || remaining.length === 0) {
      void vscode.window.showInformationMessage('Tabd: No remaining plan steps.');
      return;
    }

    const next =
      remaining.find((s) => s.step_index > plan.cursor_idx) ?? remaining[0];
    if (!next) {
      return;
    }

    plan.cursor_idx = next.step_index;
    this.hooks.sendPlanAction(plan.id, 'nextStep');
    await this.previewStep(plan, next);
  }

  /**
   * Opens a diff preview (for cross-file steps) or jumps & renders the step suggestion
   * in the active editor, marking the step as reviewed.
   */
  public async previewStep(plan: WirePlan, step: WirePlanStep): Promise<void> {
    this.markStepReviewed(plan.id, step.step_index);

    const activeUri = vscode.window.activeTextEditor?.document.uri.toString();
    const isCrossFile = activeUri !== step.uri;

    if (isCrossFile) {
      await this.openCrossFileDiffPreview(plan, step);
    } else {
      await this.hooks.presentStepSuggestion(step.suggestion);
    }

    if (step.suggestion.safety_flags.length > 0) {
      const summary = formatSafetyFlagsSummary(step.suggestion.safety_flags);
      const displayPath = formatDisplayPath(step.uri);
      void vscode.window.showWarningMessage(
        `Tabd Plan Step ${step.step_index + 1}/${plan.steps.length} (${displayPath}) has safety flags: ${summary}`,
      );
    }
  }

  /**
   * Enforces the security rule: bulk `acceptPlan` is blocked until every remaining step's
   * diff (target path, patch hunks, and `SafetyFlag` warnings) has been presented to the user
   * and explicitly confirmed.
   */
  public async acceptRemainingWithGuard(): Promise<void> {
    const plan = this.activePlan;
    const remaining = this.getRemainingSteps(plan);
    if (!plan || remaining.length === 0) {
      void vscode.window.showInformationMessage('Tabd: No active plan steps to apply.');
      return;
    }

    // Always present the combined diff review (or vscode.diff for a single cross-file step)
    // before allowing bulk confirmation.
    if (remaining.length === 1 && remaining[0]) {
      const single = remaining[0];
      await this.openCrossFileDiffPreview(plan, single);
      this.markStepReviewed(plan.id, single.step_index);
    } else {
      await this.openCombinedDiffReview(plan);
      for (const step of remaining) {
        this.markStepReviewed(plan.id, step.step_index);
      }
    }

    const reviewed = this.reviewedStepsByPlan.get(plan.id);
    const unreviewed = remaining.filter((s) => !reviewed?.has(s.step_index));
    if (unreviewed.length > 0) {
      void vscode.window.showWarningMessage(
        `Tabd: ${unreviewed.length} plan step(s) still require diff review before bulk apply.`,
      );
      return;
    }

    const allFlags = collectPlanSafetyFlags(remaining);
    const targetPaths = Array.from(
      new Set(remaining.map((s) => formatDisplayPath(s.uri))),
    );

    const detailLines: string[] = [
      `Remaining steps: ${remaining.length} of ${plan.steps.length}`,
      `Target files (${targetPaths.length}):`,
      ...targetPaths.map((p) => `  • ${p}`),
    ];

    if (allFlags.length > 0) {
      detailLines.push('');
      detailLines.push('Safety Warnings:');
      for (const entry of allFlags) {
        const desc = describeSafetyFlag(entry.flag);
        detailLines.push(
          `  • [Step ${entry.stepIndex + 1} · ${formatDisplayPath(entry.uri)}] ${desc.label}: ${desc.detail}`,
        );
      }
    }

    const applyLabel = `Apply All (${remaining.length} Step${remaining.length === 1 ? '' : 's'})`;
    const inspectLabel = 'Inspect Step Diffs';
    const message =
      allFlags.length > 0
        ? `Tabd: Review complete — bulk-apply ${remaining.length} plan step(s) with safety warnings?`
        : `Tabd: Review complete — bulk-apply ${remaining.length} remaining plan step(s)?`;

    const choice =
      allFlags.length > 0
        ? await vscode.window.showWarningMessage(
            message,
            { modal: true, detail: detailLines.join('\n') },
            applyLabel,
            inspectLabel,
          )
        : await vscode.window.showInformationMessage(
            message,
            { modal: true, detail: detailLines.join('\n') },
            applyLabel,
            inspectLabel,
          );

    if (choice === inspectLabel) {
      const first = remaining[0];
      if (first) {
        await this.openCrossFileDiffPreview(plan, first);
      }
      return;
    }

    if (choice === applyLabel) {
      this.hooks.sendPlanAction(plan.id, 'acceptAll');
      for (const step of remaining) {
        step.status = 'Accepted';
      }
      this.hooks.onPlanStateChanged(null);
    }
  }

  public async provideTextDocumentContent(uri: vscode.Uri): Promise<string> {
    const segments = uri.path.split('/').filter((s) => s.length > 0);
    const kind = segments[0];
    const planIdRaw = segments[1];
    const planId = planIdRaw !== undefined ? Number(planIdRaw) : NaN;
    const plan = Number.isFinite(planId) ? this.plansById.get(planId) : undefined;

    if (!plan) {
      return '// Tabd plan is no longer active.';
    }

    if (kind === 'step') {
      const stepIndex = Number(segments[2]);
      const step = plan.steps.find((s) => s.step_index === stepIndex);
      if (!step) {
        return '// Tabd plan step not found.';
      }
      try {
        const originalText = await readTargetDocumentText(vscode.Uri.parse(step.uri));
        return applyWirePatchesToText(originalText, step.suggestion.patches);
      } catch (err) {
        const msg = err instanceof Error ? err.message : String(err);
        return `// Failed to read target file ${step.uri}: ${msg}`;
      }
    }

    if (kind === 'review') {
      return this.buildCombinedDiffDocument(plan);
    }

    return '';
  }

  public dispose(): void {
    this.onDidChangeEmitter.dispose();
    this.registration.dispose();
  }

  private async openCrossFileDiffPreview(
    plan: WirePlan,
    step: WirePlanStep,
  ): Promise<void> {
    const targetUri = vscode.Uri.parse(step.uri);
    const proposedUri = buildStepVirtualUri(plan.id, step);
    const displayPath = formatDisplayPath(step.uri);
    const safetySuffix =
      step.suggestion.safety_flags.length > 0
        ? ` [⚠ ${formatSafetyFlagsSummary(step.suggestion.safety_flags)}]`
        : '';
    const title = `Tabd Plan [${step.step_index + 1}/${plan.steps.length}]: ${displayPath}${safetySuffix}`;

    this.onDidChangeEmitter.fire(proposedUri);

    await vscode.commands.executeCommand(
      'vscode.diff',
      targetUri,
      proposedUri,
      title,
      {
        preview: true,
        preserveFocus: false,
      },
    );
  }

  private async openCombinedDiffReview(plan: WirePlan): Promise<void> {
    const reviewUri = buildCombinedReviewUri(plan.id);
    this.onDidChangeEmitter.fire(reviewUri);
    const doc = await vscode.workspace.openTextDocument(reviewUri);
    await vscode.window.showTextDocument(doc, {
      preview: true,
      preserveFocus: false,
      viewColumn: vscode.ViewColumn.Beside,
    });
  }

  private buildCombinedDiffDocument(plan: WirePlan): string {
    const remaining = this.getRemainingSteps(plan);
    const lines: string[] = [
      `# Tabd Propagation Plan #${plan.id} — Diff Review`,
      `# Remaining steps: ${remaining.length} / ${plan.steps.length}`,
      `# Every step target path, diff hunk, and SafetyFlag warning is listed below.`,
      '',
    ];

    for (const step of remaining) {
      const displayPath = formatDisplayPath(step.uri);
      lines.push(
        `================================================================================`,
      );
      lines.push(
        `Step ${step.step_index + 1}/${plan.steps.length} (${step.status}) — ${displayPath} (line ~${step.anchor.approx_line + 1})`,
      );
      lines.push(`URI: ${step.uri}`);

      if (step.suggestion.safety_flags.length > 0) {
        lines.push(`SAFETY WARNINGS:`);
        for (const flag of step.suggestion.safety_flags) {
          const desc = describeSafetyFlag(flag);
          lines.push(`  [!] ${desc.label}: ${desc.detail}`);
        }
      }

      if (step.anchor.context_before.length > 0) {
        for (const ctx of step.anchor.context_before) {
          lines.push(`  ${ctx}`);
        }
      }

      for (const patch of step.suggestion.patches) {
        lines.push(
          `@@ -${patch.range[0].line + 1},${patch.range[0].col + 1} +${patch.range[1].line + 1},${patch.range[1].col + 1} @@`,
        );
        if (patch.old_text.length > 0) {
          for (const oldLine of patch.old_text.split(/\r?\n/)) {
            lines.push(`-${oldLine}`);
          }
        }
        if (patch.new_text.length > 0) {
          for (const newLine of patch.new_text.split(/\r?\n/)) {
            lines.push(`+${newLine}`);
          }
        }
      }

      if (step.anchor.context_after.length > 0) {
        for (const ctx of step.anchor.context_after) {
          lines.push(`  ${ctx}`);
        }
      }

      lines.push('');
    }

    return lines.join('\n');
  }

  private markStepReviewed(planId: PlanId, stepIndex: number): void {
    let set = this.reviewedStepsByPlan.get(planId);
    if (!set) {
      set = new Set();
      this.reviewedStepsByPlan.set(planId, set);
    }
    set.add(stepIndex);
  }

  private firePlanUrisChanged(plan: WirePlan): void {
    this.onDidChangeEmitter.fire(buildCombinedReviewUri(plan.id));
    for (const step of plan.steps) {
      this.onDidChangeEmitter.fire(buildStepVirtualUri(plan.id, step));
    }
  }
}

function buildStepVirtualUri(planId: PlanId, step: WirePlanStep): vscode.Uri {
  const fileName = path.basename(vscode.Uri.parse(step.uri).path || 'step.txt');
  return vscode.Uri.from({
    scheme: PLAN_DIFF_SCHEME,
    path: `/step/${planId}/${step.step_index}/${fileName}`,
    query: `target=${encodeURIComponent(step.uri)}`,
  });
}

function buildCombinedReviewUri(planId: PlanId): vscode.Uri {
  return vscode.Uri.from({
    scheme: PLAN_DIFF_SCHEME,
    path: `/review/${planId}/plan-${planId}.diff`,
  });
}

async function readTargetDocumentText(uri: vscode.Uri): Promise<string> {
  const targetStr = uri.toString();
  const openDoc = vscode.workspace.textDocuments.find(
    (d) => d.uri.toString() === targetStr,
  );
  if (openDoc) {
    return openDoc.getText();
  }
  const bytes = await vscode.workspace.fs.readFile(uri);
  return Buffer.from(bytes).toString('utf8');
}

function formatDisplayPath(uriString: string): string {
  const parsed = vscode.Uri.parse(uriString);
  if (parsed.scheme === 'file') {
    return vscode.workspace.asRelativePath(parsed, false);
  }
  return uriString;
}

function collectPlanSafetyFlags(
  steps: readonly WirePlanStep[],
): Array<{ stepIndex: number; uri: string; flag: SafetyFlag }> {
  const out: Array<{ stepIndex: number; uri: string; flag: SafetyFlag }> = [];
  for (const step of steps) {
    for (const flag of step.suggestion.safety_flags) {
      out.push({
        stepIndex: step.step_index,
        uri: step.uri,
        flag,
      });
    }
  }
  return out;
}
