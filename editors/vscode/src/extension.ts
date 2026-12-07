import * as vscode from 'vscode';
import {
  LanguageClient,
  LanguageClientOptions,
  RevealOutputChannelOn,
  ServerOptions,
  State,
} from 'vscode-languageclient/node';
import { registerCommands, TabdController } from './commands';
import { DiffRenderer } from './diffRenderer';
import { TabdInlineCompletionProvider } from './inlineProvider';
import { PlanViewManager } from './planView';
import {
  ClearSuggestionParams,
  ClientOutcomeDto,
  ConsentDecisionParams,
  ConsentRequiredParams,
  getMethodNames,
  LspClientSignal,
  MethodNames,
  normalizeWirePlan,
  normalizeWireSuggestion,
  PlanActionKind,
  PlanId,
  StatusSnapshot,
  SuggestRequestParams,
  SuggestResponse,
  WirePlan,
  WireSuggestion,
} from './protocol';
import { DocumentSyncTracker, PublishDiagnosticsParams } from './sync';

let activeController: TabdExtensionController | undefined;

export async function activate(context: vscode.ExtensionContext): Promise<void> {
  const controller = new TabdExtensionController(context);
  activeController = controller;
  context.subscriptions.push(controller);

  registerCommands(context, controller);
  await controller.initialize();
}

export async function deactivate(): Promise<void> {
  if (activeController) {
    await activeController.stopClient();
    activeController = undefined;
  }
}

class TabdExtensionController implements TabdController, vscode.Disposable {
  private readonly outputChannel: vscode.OutputChannel;
  private readonly statusBarItem: vscode.StatusBarItem;
  private readonly syncTracker: DocumentSyncTracker;
  private readonly inlineProvider: TabdInlineCompletionProvider;
  private readonly diffRenderer: DiffRenderer;
  private readonly planView: PlanViewManager;
  private readonly disposables: vscode.Disposable[] = [];

  private client: LanguageClient | null = null;
  private methodNames: MethodNames = getMethodNames();
  private activeSuggestion: WireSuggestion | null = null;
  private lastStatus: StatusSnapshot | null = null;
  private pendingConsent: ConsentRequiredParams | null = null;
  private consentPromptOpen = false;
  private restarting = false;

  constructor(_context: vscode.ExtensionContext) {
    this.outputChannel = vscode.window.createOutputChannel('Tabd');
    this.statusBarItem = vscode.window.createStatusBarItem(
      vscode.StatusBarAlignment.Right,
      100,
    );
    this.statusBarItem.command = 'tabd.showStatus';

    this.diffRenderer = new DiffRenderer();

    this.inlineProvider = new TabdInlineCompletionProvider({
      reportOutcome: (outcome) => this.sendOutcome(outcome),
      onCompletionMenuStateChanged: (open) =>
        this.syncTracker.setCompletionMenuOpen(open),
    });

    this.syncTracker = new DocumentSyncTracker(
      {
        sendContextSignal: (signal) => this.sendContextSignal(signal),
        sendDiagnostics: (params) => this.sendDiagnostics(params),
      },
      {
        onUndoDetected: (uri, version) => {
          this.inlineProvider.handleUndo(uri, version);
        },
        onActiveEditorChanged: (editor) => {
          this.handleActiveEditorChanged(editor);
        },
        onSelectionMoved: (editor) => {
          if (
            this.activeSuggestion &&
            this.activeSuggestion.uri === editor.document.uri.toString() &&
            this.activeSuggestion.presentation === 'Jump'
          ) {
            this.diffRenderer.render(editor, this.activeSuggestion);
          }
        },
      },
    );

    this.planView = new PlanViewManager({
      sendPlanAction: (planId, action) => this.sendPlanAction(planId, action),
      presentStepSuggestion: (suggestion) => this.presentSuggestion(suggestion),
      onPlanStateChanged: (plan) => this.handlePlanStateChanged(plan),
    });

    this.disposables.push(
      this.outputChannel,
      this.statusBarItem,
      this.diffRenderer,
      this.inlineProvider,
      this.syncTracker,
      this.planView,
      vscode.workspace.onDidChangeConfiguration((event) => {
        void this.handleConfigurationChange(event);
      }),
    );
  }

  public async initialize(): Promise<void> {
    await this.setContextKey('tabd.suggestionVisible', false);
    await this.setContextKey('tabd.planActive', false);
    this.updateStatusBar();

    if (this.isEnabled()) {
      await this.startClient();
    }
  }

  public getActiveSuggestion(): WireSuggestion | null {
    return this.activeSuggestion;
  }

  public getSyncTracker(): DocumentSyncTracker {
    return this.syncTracker;
  }

  public getInlineProvider(): TabdInlineCompletionProvider {
    return this.inlineProvider;
  }

  public getDiffRenderer(): DiffRenderer {
    return this.diffRenderer;
  }

  public getPlanView(): PlanViewManager {
    return this.planView;
  }

  public async presentSuggestion(suggestion: WireSuggestion): Promise<void> {
    this.activeSuggestion = suggestion;
    await this.setContextKey('tabd.suggestionVisible', true);

    const activeEditor = vscode.window.activeTextEditor;
    const matchesActive =
      activeEditor !== undefined &&
      activeEditor.document.uri.toString() === suggestion.uri;

    if (suggestion.presentation === 'GhostText') {
      this.diffRenderer.clear();
      if (matchesActive && activeEditor && suggestion.safety_flags.length > 0) {
        this.diffRenderer.render(activeEditor, suggestion);
      }
      this.inlineProvider.setGhostSuggestion(suggestion);
      if (matchesActive) {
        await vscode.commands.executeCommand('editor.action.inlineSuggest.trigger');
      }
      return;
    }

    // InlineDiff or Jump presentation
    this.inlineProvider.clear();
    await vscode.commands.executeCommand('editor.action.inlineSuggest.hide');

    if (matchesActive && activeEditor) {
      this.diffRenderer.render(activeEditor, suggestion);
      this.inlineProvider.markShown(suggestion.id);
    }
  }

  public async updateRemainingSuggestion(suggestion: WireSuggestion): Promise<void> {
    await this.presentSuggestion(suggestion);
  }

  public async clearActiveSuggestion(_reason?: string): Promise<void> {
    this.activeSuggestion = null;
    this.inlineProvider.clear();
    this.diffRenderer.clear();
    await this.setContextKey('tabd.suggestionVisible', false);
    await vscode.commands.executeCommand('editor.action.inlineSuggest.hide');
  }

  public async requestManualSuggest(
    params: SuggestRequestParams,
  ): Promise<SuggestResponse | null> {
    if (!this.isClientRunning() || !this.client) {
      return null;
    }
    try {
      const raw = await this.client.sendRequest<unknown>(
        this.methodNames.suggest,
        params,
      );
      if (raw == null) {
        return { suggestion: null, no_edit: true };
      }
      const direct = normalizeWireSuggestion(raw);
      if (direct) {
        return { suggestion: direct, no_edit: false };
      }
      const wrapped = raw as SuggestResponse;
      const inner = wrapped.suggestion
        ? normalizeWireSuggestion(wrapped.suggestion)
        : null;
      return {
        suggestion: inner,
        no_edit: wrapped.no_edit ?? inner === null,
      };
    } catch (err) {
      this.logError(`Request ${this.methodNames.suggest} failed`, err);
      return null;
    }
  }

  public async requestStatus(): Promise<StatusSnapshot | null> {
    if (!this.isClientRunning() || !this.client) {
      return this.lastStatus;
    }
    try {
      const snapshot = await this.client.sendRequest<StatusSnapshot | null>(
        this.methodNames.status,
        {},
      );
      if (snapshot) {
        this.lastStatus = snapshot;
        this.updateStatusBar();
      }
      return snapshot ?? this.lastStatus;
    } catch (err) {
      this.logError(`Request ${this.methodNames.status} failed`, err);
      return this.lastStatus;
    }
  }

  public async promptConsent(): Promise<void> {
    if (this.pendingConsent) {
      await this.showConsentModal(this.pendingConsent);
      return;
    }
    const status = await this.requestStatus();
    const hostedBackend =
      (status?.fast_backend && !status.fast_backend.is_local
        ? status.fast_backend
        : null) ??
      (status?.deep_backend && !status.deep_backend.is_local
        ? status.deep_backend
        : null);
    if (!hostedBackend) {
      void vscode.window.showInformationMessage(
        'Tabd: No hosted backend requires consent.',
      );
      return;
    }
    await this.showConsentModal({
      backend_id: hostedBackend.id,
      endpoint: hostedBackend.endpoint,
      summary:
        'Tabd will send the active editable window, recent edit history, nearby diagnostics, and non-ignored context snippets to this hosted backend.',
    });
  }

  public sendPlanAction(planId: PlanId, action: PlanActionKind): void {
    this.sendContextSignal({
      type: 'planAction',
      plan_id: planId,
      action,
    });
  }

  public async stopClient(): Promise<void> {
    await this.clearActiveSuggestion();
    this.planView.setPlan(null);

    if (this.client) {
      const toStop = this.client;
      this.client = null;
      try {
        await toStop.stop();
      } catch (err) {
        this.logError('Error stopping tabd LanguageClient', err);
      }
    }
    this.updateStatusBar();
  }

  public dispose(): void {
    void this.stopClient();
    for (const d of this.disposables) {
      d.dispose();
    }
    this.disposables.length = 0;
  }

  private isEnabled(): boolean {
    return vscode.workspace.getConfiguration('tabd').get<boolean>('enabled', true);
  }

  private isClientRunning(): boolean {
    return this.client !== null && this.client.state === State.Running;
  }

  private async startClient(): Promise<void> {
    if (this.client) {
      return;
    }

    this.methodNames = getMethodNames();
    const cfg = vscode.workspace.getConfiguration('tabd');
    const binaryPath = cfg.get<string>('binaryPath', 'tabd').trim() || 'tabd';
    const configPath = cfg.get<string>('configPath', '').trim();
    const extraArgs = cfg.get<string[]>('extraArgs', []);

    const args: string[] = ['lsp'];
    const firstFolder = vscode.workspace.workspaceFolders?.[0];
    if (firstFolder && firstFolder.uri.scheme === 'file') {
      args.push('--workspace', firstFolder.uri.fsPath);
    }
    if (configPath.length > 0) {
      args.push('--config', configPath);
    }
    for (const arg of extraArgs) {
      if (typeof arg === 'string' && arg.length > 0) {
        args.push(arg);
      }
    }

    const serverOptions: ServerOptions = {
      run: {
        command: binaryPath,
        args,
      },
      debug: {
        command: binaryPath,
        args,
      },
    };

    const clientOptions: LanguageClientOptions = {
      documentSelector: [{ scheme: 'file' }, { scheme: 'untitled' }],
      outputChannel: this.outputChannel,
      revealOutputChannelOn: RevealOutputChannelOn.Never,
      initializationOptions: {
        positionEncoding: 'utf-16',
        methodNames: this.methodNames,
      },
    };

    const client = new LanguageClient(
      'tabd',
      'Tabd Language Server',
      serverOptions,
      clientOptions,
    );

    this.registerServerNotificationHandlers(client);
    this.disposables.push(
      client.onDidChangeState(() => {
        this.updateStatusBar();
      }),
    );
    this.client = client;

    try {
      await client.start();
      this.syncTracker.syncActiveEditorNow();
      void this.requestStatus();
    } catch (err) {
      this.client = null;
      this.logError(`Failed to start "${binaryPath} ${args.join(' ')}"`, err);
      void vscode.window.showErrorMessage(
        `Tabd: Failed to launch "${binaryPath} lsp". Check "tabd.binaryPath" and the Tabd output channel.`,
      );
    }
    this.updateStatusBar();
  }

  private registerServerNotificationHandlers(client: LanguageClient): void {
    client.onNotification(
      this.methodNames.suggestionNotification,
      (params: unknown) => {
        const normalized = normalizeWireSuggestion(params);
        if (normalized) {
          void this.presentSuggestion(normalized);
        }
      },
    );

    client.onNotification(
      this.methodNames.clearSuggestionNotification,
      (params: ClearSuggestionParams) => {
        if (this.activeSuggestion && this.activeSuggestion.uri === params.uri) {
          void this.clearActiveSuggestion(params.reason);
        }
      },
    );

    client.onNotification(this.methodNames.planNotification, (rawPlan: unknown) => {
      const normalized = normalizeWirePlan(rawPlan);
      if (normalized) {
        this.planView.setPlan(normalized);
      }
    });

    client.onNotification(
      this.methodNames.consentRequiredNotification,
      (params: ConsentRequiredParams) => {
        this.pendingConsent = params;
        this.updateStatusBar();
        void this.showConsentModal(params);
      },
    );

    client.onNotification(
      this.methodNames.statusUpdateNotification,
      (snapshot: StatusSnapshot) => {
        this.lastStatus = snapshot;
        if (snapshot.consent_approved || snapshot.local_only) {
          this.pendingConsent = null;
        }
        this.updateStatusBar();
      },
    );
  }

  private async showConsentModal(params: ConsentRequiredParams): Promise<void> {
    if (this.consentPromptOpen) {
      return;
    }
    this.consentPromptOpen = true;
    try {
      const approveLabel = 'Approve Egress';
      const denyLabel = 'Deny (Keep Local)';
      const detail = [
        `Backend: ${params.backend_id}`,
        `Endpoint: ${params.endpoint}`,
        '',
        params.summary,
        '',
        'Ignored files and detected secrets remain blocked locally before transmission.',
      ].join('\n');

      const choice = await vscode.window.showWarningMessage(
        `Tabd: Allow sending workspace context to hosted backend "${params.backend_id}"?`,
        { modal: true, detail },
        approveLabel,
        denyLabel,
      );

      if (choice === undefined) {
        return;
      }

      const approved = choice === approveLabel;
      await this.sendConsentDecision({
        backend_id: params.backend_id,
        endpoint: params.endpoint,
        approved,
      });

      if (approved) {
        this.pendingConsent = null;
      }
      this.updateStatusBar();
    } finally {
      this.consentPromptOpen = false;
    }
  }

  private async sendConsentDecision(decision: ConsentDecisionParams): Promise<void> {
    if (!this.isClientRunning() || !this.client) {
      return;
    }
    try {
      const updated = await this.client.sendRequest<StatusSnapshot | null>(
        this.methodNames.consent,
        decision,
      );
      if (updated) {
        this.lastStatus = updated;
      }
    } catch {
      try {
        await this.client.sendNotification(this.methodNames.consent, decision);
      } catch (err) {
        this.logError(`Failed to send ${this.methodNames.consent}`, err);
      }
    }
  }

  private sendContextSignal(signal: LspClientSignal): void {
    if (!this.isClientRunning() || !this.client) {
      return;
    }
    void this.client.sendNotification(this.methodNames.context, signal).catch((err) => {
      this.logError(`Notification ${this.methodNames.context} failed`, err);
    });
  }

  private sendOutcome(outcome: ClientOutcomeDto): void {
    if (!this.isClientRunning() || !this.client) {
      return;
    }
    void this.client.sendNotification(this.methodNames.outcome, outcome).catch((err) => {
      this.logError(`Notification ${this.methodNames.outcome} failed`, err);
    });
  }

  private sendDiagnostics(params: PublishDiagnosticsParams): void {
    if (!this.isClientRunning() || !this.client) {
      return;
    }
    void this.client
      .sendNotification('textDocument/publishDiagnostics', params)
      .catch((err) => {
        this.logError('Notification textDocument/publishDiagnostics failed', err);
      });
  }

  private handleActiveEditorChanged(editor: vscode.TextEditor | undefined): void {
    if (!this.activeSuggestion) {
      return;
    }
    if (!editor || editor.document.uri.toString() !== this.activeSuggestion.uri) {
      this.diffRenderer.clear();
      this.inlineProvider.clear();
      return;
    }
    void this.presentSuggestion(this.activeSuggestion);
  }

  private handlePlanStateChanged(plan: WirePlan | null): void {
    const active = plan !== null && this.planView.hasActivePlan();
    void this.setContextKey('tabd.planActive', active);
    this.updateStatusBar();
  }

  private async handleConfigurationChange(
    event: vscode.ConfigurationChangeEvent,
  ): Promise<void> {
    if (event.affectsConfiguration('tabd.showStatusBar')) {
      this.updateStatusBar();
    }

    const restartRequired =
      event.affectsConfiguration('tabd.enabled') ||
      event.affectsConfiguration('tabd.binaryPath') ||
      event.affectsConfiguration('tabd.configPath') ||
      event.affectsConfiguration('tabd.extraArgs') ||
      event.affectsConfiguration('tabd.methodNames');

    if (!restartRequired || this.restarting) {
      return;
    }

    this.restarting = true;
    try {
      await this.stopClient();
      if (this.isEnabled()) {
        await this.startClient();
      }
    } finally {
      this.restarting = false;
    }
  }

  private updateStatusBar(): void {
    const show = vscode.workspace
      .getConfiguration('tabd')
      .get<boolean>('showStatusBar', true);
    if (!show) {
      this.statusBarItem.hide();
      return;
    }

    if (!this.isEnabled()) {
      this.statusBarItem.text = '$(circle-slash) Tabd: Off';
      this.statusBarItem.tooltip = 'Tabd is disabled. Click to view status.';
      this.statusBarItem.show();
      return;
    }

    if (!this.isClientRunning()) {
      this.statusBarItem.text = '$(sync~spin) Tabd: Starting';
      this.statusBarItem.tooltip = 'Tabd language server is starting or stopped.';
      this.statusBarItem.show();
      return;
    }

    const status = this.lastStatus;
    if (!status) {
      this.statusBarItem.text = '$(sparkle) Tabd';
      this.statusBarItem.tooltip = 'Tabd is running. Click for status.';
      this.statusBarItem.show();
      return;
    }

    if (this.pendingConsent || (!status.local_only && !status.consent_approved)) {
      this.statusBarItem.text = '$(warning) Tabd: Consent Required';
      this.statusBarItem.tooltip =
        'Hosted backend egress requires workspace consent. Click to review.';
      this.statusBarItem.show();
      return;
    }

    const fast = status.fast_backend ?? null;
    const deep = status.deep_backend ?? null;
    const primary = fast ?? deep;
    const isCacheOnly = primary?.cache_only ?? false;
    const tierLabel = isCacheOnly
      ? 'CacheOnly'
      : primary
        ? primary.id
        : 'Ready';

    const parts: string[] = [];
    const tierIcon = isCacheOnly ? '$(shield)' : '$(sparkle)';
    parts.push(`${tierIcon} Tabd: ${tierLabel}`);

    const totalShown = status.cache_hits + status.total_requests;
    if (totalShown > 0) {
      const pct = Math.round((status.cache_hits / totalShown) * 100);
      parts.push(`${pct}% cache`);
    }

    if (primary?.quota) {
      const limit = primary.quota.requests_per_hour_limit;
      parts.push(
        limit != null
          ? `${primary.quota.requests_in_last_hour}/${limit} req`
          : `${primary.quota.requests_in_last_hour} req`,
      );
    }

    if (status.session_cost_usd > 0) {
      parts.push(`$${status.session_cost_usd.toFixed(4)}`);
    }

    const remainingPlan = this.planView.getRemainingSteps();
    const activePlan = this.planView.getPlan();
    if (remainingPlan.length > 0 && activePlan) {
      parts.push(`Plan ${activePlan.cursor_idx + 1}/${activePlan.steps.length}`);
    } else if (status.active_plan_id != null) {
      parts.push(`Plan #${status.active_plan_id}`);
    }

    this.statusBarItem.text = parts.join(' · ');

    const tooltipLines: string[] = [
      `Fast: ${fast ? `${fast.id} (${fast.endpoint})` : 'none'}`,
      `Deep: ${deep ? `${deep.id} (${deep.endpoint})` : 'none'}`,
      `Trigger: ${status.trigger_preset}`,
      `Tokens (session): in=${status.total_input_tokens} (cached=${status.total_cached_input_tokens}), out=${status.total_output_tokens}`,
      `Spend (session): $${status.session_cost_usd.toFixed(4)} (saved $${status.session_cache_savings_usd.toFixed(4)} via cache)`,
    ];
    if (primary?.quota) {
      tooltipLines.push(
        `Tokens today: ${primary.quota.tokens_today}${primary.quota.tokens_per_day_limit != null ? ` / ${primary.quota.tokens_per_day_limit}` : ''}`,
      );
    }
    tooltipLines.push('Click for detailed Tabd status.');
    this.statusBarItem.tooltip = tooltipLines.join('\n');
    this.statusBarItem.show();
  }

  private async setContextKey(key: string, value: boolean): Promise<void> {
    await vscode.commands.executeCommand('setContext', key, value);
  }

  private logError(context: string, err: unknown): void {
    const message = err instanceof Error ? err.stack ?? err.message : String(err);
    this.outputChannel.appendLine(`[error] ${context}: ${message}`);
  }
}
