import * as vscode from 'vscode';

/** Canonical file:// (or untitled:) document URI string. */
export type DocumentUri = string;

export type SuggestionId = number;
export type PlanId = number;

/**
 * 0-based line and column coordinate matching `tabd_core::document::LineCol`.
 * Column units match the negotiated LSP position encoding (`utf-16` default).
 */
export interface LineCol {
  line: number;
  col: number;
}

export interface LineRange {
  start_line: number;
  end_line_excl: number;
}

export type SuggestionKind = 'Completion' | 'Edit' | 'Jump';
export type PresentationMode = 'GhostText' | 'InlineDiff' | 'Jump';
export type ModelTier = 'Fast' | 'Deep';
export type SuggestionOrigin = 'Fresh' | 'TypeThrough' | 'Speculative' | 'PlanStep';
export type StepStatus = 'Pending' | 'Active' | 'Accepted' | 'Rejected' | 'Invalidated';

/**
 * Rust `tabd_core::types::SafetyFlag` serialized via Serde's default external tagging.
 */
export type SafetyFlag =
  | { AddedUrl: string }
  | { ShellCommand: string }
  | { DependencyChange: string };

export interface WirePatch {
  range: [LineCol, LineCol];
  old_text: string;
  new_text: string;
  word_segments: string[];
}

export interface WireSuggestion {
  id: SuggestionId;
  kind: SuggestionKind;
  presentation: PresentationMode;
  uri: DocumentUri;
  base_version: number;
  patches: WirePatch[];
  cursor_target?: LineCol | null;
  tier: ModelTier;
  origin: SuggestionOrigin;
  accept_prob?: number | null;
  safety_flags: SafetyFlag[];
  /** Tuple of `[plan_id, step_index, total_steps]`. */
  plan_ref?: [PlanId, number, number] | null;
  created_ts_ms: number;
}

export interface ContentAnchor {
  target_lines: string[];
  context_before: string[];
  context_after: string[];
  approx_line: number;
}

export interface WirePlanStep {
  step_index: number;
  uri: DocumentUri;
  anchor: ContentAnchor;
  unopened_file_hash?: string | number[] | null;
  suggestion: WireSuggestion;
  status: StepStatus;
}

export interface WirePlan {
  id: PlanId;
  origin_event_id: number;
  steps: WirePlanStep[];
  cursor_idx: number;
  consecutive_rejects: number;
  created_ts_ms: number;
}

export type OutcomeKind =
  | 'shown'
  | 'accepted'
  | 'partiallyAccepted'
  | 'rejected'
  | 'ignored'
  | 'undoneAfterAccept';

export interface ClientOutcomeDto {
  outcome: OutcomeKind;
  suggestion_id: SuggestionId;
  accepted_chars?: number;
  ts_ms: number;
}

export type PlanActionKind =
  | 'nextStep'
  | 'prevStep'
  | 'acceptStep'
  | 'rejectStep'
  | 'acceptAll'
  | 'dismiss'
  | 'inspect';

export type EditClassificationSource = 'undo' | 'redo' | 'external';

/**
 * Mirrors `tabd_protocol::messages::LspClientSignal` (`#[serde(tag = "type", rename_all = "camelCase")]`).
 */
export type LspClientSignal =
  | {
      type: 'contextUpdate';
      uri: DocumentUri;
      cursor: LineCol | null;
      selection: [LineCol, LineCol] | null;
      visible_range: [LineCol, LineCol] | null;
      multi_cursor_count: number;
      completion_menu_open: boolean;
      focused: boolean;
      mode: string | null;
    }
  | {
      type: 'editorInsertedText';
      uri: DocumentUri;
      version: number;
      range: [LineCol, LineCol];
      text: string;
      cursor_after: LineCol;
    }
  | {
      type: 'editClassification';
      uri: DocumentUri;
      version: number;
      source: EditClassificationSource;
    }
  | ({
      type: 'outcomeReport';
    } & ClientOutcomeDto)
  | {
      type: 'planAction';
      plan_id: PlanId;
      action: PlanActionKind;
    };

export interface ClearSuggestionParams {
  uri: DocumentUri;
  reason: string;
}

export interface ConsentRequiredParams {
  backend_id: string;
  endpoint: string;
  summary: string;
}

export interface QuotaSnapshotDto {
  backend_id: string;
  requests_in_last_hour: number;
  requests_per_hour_limit?: number | null;
  tokens_today: number;
  tokens_per_day_limit?: number | null;
  billing_units_today?: number;
  session_cost_usd?: number;
  session_cache_savings_usd?: number;
  daily_cost_usd?: number;
  session_input_tokens?: number;
  session_cached_input_tokens?: number;
  session_cache_write_tokens?: number;
  session_output_tokens?: number;
  cache_only: boolean;
}

export interface BackendStatusDto {
  id: string;
  endpoint: string;
  is_local: boolean;
  cache_only: boolean;
  quota: QuotaSnapshotDto;
}

export interface StatusSnapshot {
  session_id: string;
  workspace_hash: string;
  local_only: boolean;
  consent_approved: boolean;
  trigger_preset: string;
  active_uri?: DocumentUri | null;
  has_active_suggestion: boolean;
  active_plan_id?: PlanId | null;
  cache_hits: number;
  total_requests: number;
  session_cost_usd: number;
  session_cache_savings_usd: number;
  total_input_tokens: number;
  total_cached_input_tokens: number;
  total_output_tokens: number;
  fast_backend?: BackendStatusDto | null;
  deep_backend?: BackendStatusDto | null;
}

/**
 * Mirrors `tabd_protocol::messages::LspNotification` (`#[serde(tag = "method", content = "params")]`).
 */
export type LspNotification =
  | { method: 'tabd/suggestion'; params: WireSuggestion }
  | { method: 'tabd/clearSuggestion'; params: ClearSuggestionParams }
  | { method: 'tabd/plan'; params: WirePlan }
  | { method: 'tabd/consentRequired'; params: ConsentRequiredParams }
  | { method: 'tabd/statusUpdate'; params: StatusSnapshot };

export type SuggestReason =
  | 'typing'
  | 'manual'
  | 'cycling'
  | 'cursorMove'
  | 'postAccept'
  | 'demandWiden';

export interface SuggestRequestParams {
  uri: DocumentUri;
  version: number;
  cursor: LineCol;
  reason: SuggestReason;
  selection?: [LineCol, LineCol] | null;
}

export interface SuggestResponse {
  suggestion?: WireSuggestion | null;
  no_edit?: boolean;
  reason?: string | null;
}

export interface PlanRequestParams {
  plan_id?: PlanId;
  action: PlanActionKind;
  step_index?: number;
  uri?: DocumentUri;
}

export interface ConsentDecisionParams {
  backend_id: string;
  endpoint: string;
  approved: boolean;
}

export interface MethodNames {
  suggest: string;
  context: string;
  plan: string;
  outcome: string;
  status: string;
  consent: string;
  suggestionNotification: string;
  clearSuggestionNotification: string;
  planNotification: string;
  consentRequiredNotification: string;
  statusUpdateNotification: string;
}

export const DEFAULT_METHOD_NAMES: Readonly<MethodNames> = {
  suggest: 'tabd/suggest',
  context: 'tabd/context',
  plan: 'tabd/plan',
  outcome: 'tabd/outcome',
  status: 'tabd/status',
  consent: 'tabd/consent',
  suggestionNotification: 'tabd/suggestion',
  clearSuggestionNotification: 'tabd/clearSuggestion',
  planNotification: 'tabd/plan',
  consentRequiredNotification: 'tabd/consentRequired',
  statusUpdateNotification: 'tabd/statusUpdate',
};

/**
 * Reads configurable LSP method names from `tabd.methodNames`, falling back to defaults.
 */
export function getMethodNames(): MethodNames {
  const cfg = vscode.workspace.getConfiguration('tabd');
  const raw = cfg.get<Partial<MethodNames>>('methodNames') ?? {};
  return {
    suggest: nonEmptyOr(raw.suggest, DEFAULT_METHOD_NAMES.suggest),
    context: nonEmptyOr(raw.context, DEFAULT_METHOD_NAMES.context),
    plan: nonEmptyOr(raw.plan, DEFAULT_METHOD_NAMES.plan),
    outcome: nonEmptyOr(raw.outcome, DEFAULT_METHOD_NAMES.outcome),
    status: nonEmptyOr(raw.status, DEFAULT_METHOD_NAMES.status),
    consent: nonEmptyOr(raw.consent, DEFAULT_METHOD_NAMES.consent),
    suggestionNotification: nonEmptyOr(
      raw.suggestionNotification,
      DEFAULT_METHOD_NAMES.suggestionNotification,
    ),
    clearSuggestionNotification: nonEmptyOr(
      raw.clearSuggestionNotification,
      DEFAULT_METHOD_NAMES.clearSuggestionNotification,
    ),
    planNotification: nonEmptyOr(raw.planNotification, DEFAULT_METHOD_NAMES.planNotification),
    consentRequiredNotification: nonEmptyOr(
      raw.consentRequiredNotification,
      DEFAULT_METHOD_NAMES.consentRequiredNotification,
    ),
    statusUpdateNotification: nonEmptyOr(
      raw.statusUpdateNotification,
      DEFAULT_METHOD_NAMES.statusUpdateNotification,
    ),
  };
}

function nonEmptyOr(value: string | undefined, fallback: string): string {
  return typeof value === 'string' && value.trim().length > 0 ? value.trim() : fallback;
}

export function normalizeLineColRange(
  raw: [LineCol, LineCol] | { start: LineCol; end: LineCol },
): [LineCol, LineCol] {
  if (Array.isArray(raw)) {
    return [raw[0], raw[1]];
  }
  return [raw.start, raw.end];
}

export function normalizeWireSuggestion(raw: unknown): WireSuggestion | null {
  if (!raw || typeof raw !== 'object') {
    return null;
  }
  const obj = raw as Record<string, unknown>;
  if (typeof obj['id'] !== 'number' || !Array.isArray(obj['patches'])) {
    return null;
  }
  const patches: WirePatch[] = (obj['patches'] as Array<Record<string, unknown>>).map(
    (p) => ({
      range: normalizeLineColRange(
        p['range'] as [LineCol, LineCol] | { start: LineCol; end: LineCol },
      ),
      old_text: String(p['old_text'] ?? ''),
      new_text: String(p['new_text'] ?? ''),
      word_segments: Array.isArray(p['word_segments'])
        ? (p['word_segments'] as string[])
        : [],
    }),
  );
  return {
    ...(obj as unknown as WireSuggestion),
    patches,
  };
}

export function normalizeWirePlan(raw: unknown): WirePlan | null {
  if (!raw || typeof raw !== 'object') {
    return null;
  }
  const plan = raw as WirePlan & { steps?: Array<WirePlanStep & { suggestion: unknown }> };
  if (!Array.isArray(plan.steps)) {
    return null;
  }
  return {
    ...plan,
    steps: plan.steps.map((step) => ({
      ...step,
      suggestion: normalizeWireSuggestion(step.suggestion) ?? step.suggestion,
    })),
  };
}

export function toLineCol(pos: vscode.Position): LineCol {
  return { line: pos.line, col: pos.character };
}

export function fromLineCol(lc: LineCol): vscode.Position {
  return new vscode.Position(Math.max(0, lc.line), Math.max(0, lc.col));
}

export function toVscodeRange(range: readonly [LineCol, LineCol]): vscode.Range {
  return new vscode.Range(fromLineCol(range[0]), fromLineCol(range[1]));
}

export function fromVscodeRange(range: vscode.Range): [LineCol, LineCol] {
  return [toLineCol(range.start), toLineCol(range.end)];
}

export interface DescribedSafetyFlag {
  kind: 'AddedUrl' | 'ShellCommand' | 'DependencyChange' | 'Unknown';
  label: string;
  detail: string;
}

export function describeSafetyFlag(flag: SafetyFlag): DescribedSafetyFlag {
  if ('AddedUrl' in flag) {
    return {
      kind: 'AddedUrl',
      label: 'Added URL',
      detail: flag.AddedUrl,
    };
  }
  if ('ShellCommand' in flag) {
    return {
      kind: 'ShellCommand',
      label: 'Shell Command',
      detail: flag.ShellCommand,
    };
  }
  if ('DependencyChange' in flag) {
    return {
      kind: 'DependencyChange',
      label: 'Dependency Change',
      detail: flag.DependencyChange,
    };
  }
  return {
    kind: 'Unknown',
    label: 'Safety Notice',
    detail: JSON.stringify(flag),
  };
}

export function formatSafetyFlagsSummary(flags: readonly SafetyFlag[]): string {
  if (flags.length === 0) {
    return '';
  }
  const labels = Array.from(new Set(flags.map((f) => describeSafetyFlag(f).label)));
  return labels.join(', ');
}

export function formatSafetyFlagsMarkdown(flags: readonly SafetyFlag[]): vscode.MarkdownString {
  const md = new vscode.MarkdownString();
  md.isTrusted = false;
  md.appendMarkdown('**Tabd Safety Warnings**\n\n');
  for (const flag of flags) {
    const desc = describeSafetyFlag(flag);
    md.appendMarkdown(`- **${desc.label}**: \`${escapeBackticks(desc.detail)}\`\n`);
  }
  return md;
}

function escapeBackticks(text: string): string {
  return text.replace(/`/g, '\\`');
}

/**
 * Applies `WirePatch[]` (with UTF-16 `LineCol` coordinates) to a raw file string without
 * touching an open VS Code editor buffer. Used for virtual `vscode.diff` previews.
 */
export function applyWirePatchesToText(source: string, patches: readonly WirePatch[]): string {
  if (patches.length === 0) {
    return source;
  }

  const lineBounds = computeLineBounds(source);
  const resolved = patches
    .map((patch) => {
      const start = lineColToOffset(lineBounds, source.length, patch.range[0]);
      const end = lineColToOffset(lineBounds, source.length, patch.range[1]);
      return {
        start: Math.min(start, end),
        end: Math.max(start, end),
        newText: patch.new_text,
      };
    })
    .sort((a, b) => b.start - a.start || b.end - a.end);

  let result = source;
  for (const edit of resolved) {
    result = result.slice(0, edit.start) + edit.newText + result.slice(edit.end);
  }
  return result;
}

interface LineBound {
  start: number;
  endWithoutEol: number;
}

function computeLineBounds(text: string): LineBound[] {
  const bounds: LineBound[] = [];
  let lineStart = 0;
  let i = 0;

  while (i < text.length) {
    const ch = text.charCodeAt(i);
    if (ch === 13 /* \r */) {
      bounds.push({ start: lineStart, endWithoutEol: i });
      if (i + 1 < text.length && text.charCodeAt(i + 1) === 10 /* \n */) {
        i += 2;
      } else {
        i += 1;
      }
      lineStart = i;
    } else if (ch === 10 /* \n */) {
      bounds.push({ start: lineStart, endWithoutEol: i });
      i += 1;
      lineStart = i;
    } else {
      i += 1;
    }
  }

  bounds.push({ start: lineStart, endWithoutEol: text.length });
  return bounds;
}

function lineColToOffset(bounds: readonly LineBound[], totalLen: number, lc: LineCol): number {
  if (bounds.length === 0) {
    return 0;
  }
  const lineIdx = Math.max(0, Math.min(lc.line, bounds.length - 1));
  const bound = bounds[lineIdx];
  if (!bound) {
    return totalLen;
  }
  const lineLen = Math.max(0, bound.endWithoutEol - bound.start);
  const col = Math.max(0, Math.min(lc.col, lineLen));
  return Math.min(totalLen, bound.start + col);
}
