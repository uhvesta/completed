# Tabd for VS Code (`tabd-vscode`)

Thin VS Code client for the `tabd` next-edit completion, inline diff, jump-suggestion, and multi-file edit propagation daemon.

All prompt construction, caching, context selection, filtering, secret scanning, and edit planning run inside `tabd`. This extension strictly acts as an asynchronous UI and editor-signal bridge over LSP stdio.

## Prerequisites & Setup

1. Install or build the `tabd` binary and ensure it is on your `PATH` (or set `tabd.binaryPath` in VS Code settings).
2. Install dependencies and compile the extension:

```sh
cd editors/vscode
npm install
npm run compile
```

3. Launch the Extension Development Host (`F5` in VS Code) or package with `vsce`.

## Keybindings

| Action | Default Key | `when` Context |
| --- | --- | --- |
| Accept suggestion / 2-step jump (`tabd.accept`) | `Tab` | `editorTextFocus && tabd.suggestionVisible && !suggestWidgetVisible && !editorHasMultipleSelections` |
| Accept next word (`tabd.acceptWord`) | `Ctrl+Right` / `Cmd+Right` | `editorTextFocus && tabd.suggestionVisible` |
| Reject suggestion (`tabd.reject`) | `Escape` | `editorTextFocus && tabd.suggestionVisible && !suggestWidgetVisible` |
| Manual / widen trigger (`tabd.triggerManual`) | `Alt+\` | `editorTextFocus` |
| Review & bulk-accept plan (`tabd.acceptPlan`) | `Alt+A` | `editorTextFocus && tabd.planActive` |

Additional commands available from the Command Palette:
- `Tabd: Next Plan Step` (`tabd.nextPlanStep`)
- `Tabd: Show Status` (`tabd.showStatus`)
- `Tabd: Approve Backend Egress Consent` (`tabd.approveConsent`)

## Interaction Model

- **Ghost text (`GhostText`)**: Served via VS Code's native `InlineCompletionItemProvider`.
- **Inline diffs & jumps (`InlineDiff`, `Jump`)**: Rendered asynchronously using `TextEditorDecorationType` (strikethrough deletions, inline additions, jump hints, and `SafetyFlag` wavy warnings with hover details).
- **Two-step Jump**: On a `Jump` suggestion, the first `Tab` moves the cursor to the target line/file and previews the edit; the second `Tab` applies it.
- **Demand & Widen (`Alt+\`)**: First press requests a local/function-scoped `Deep`-tier suggestion (`manual`); a second press within `600 ms` widens scope to file-level (`demandWiden`).
- **Mandatory Plan Diff Review**: `tabd.acceptPlan` (`Alt+A`) always opens a full diff review listing every remaining step's target path, diff hunks, and `SafetyFlag` warnings before asking for confirmation to bulk-apply.
- **Hosted Egress Consent**: When `tabd` emits `tabd/consentRequired`, a modal dialog presents the backend ID, endpoint, and egress summary before any context leaves the machine.

## Configuration

- `tabd.enabled`: Enable/disable the language server (`true`).
- `tabd.binaryPath`: Path to the `tabd` binary (`"tabd"`).
- `tabd.configPath`: Optional `--config <path>` passed to `tabd lsp`.
- `tabd.extraArgs`: Extra CLI arguments for `tabd lsp`.
- `tabd.showStatusBar`: Show active tier, cache hit rate, quota usage, and plan progress in the status bar (`true`).
- `tabd.showInlineDiff`: Render `InlineDiff` decorations (`true`).
- `tabd.autoCloseHeuristic`: Detect auto-closed brackets/quotes and emit `EditorInsertedText` (`true`).
- `tabd.demandWidenWindowMs`: Double-press window in milliseconds for `demandWiden` (`600`).
- `tabd.methodNames`: Configurable LSP method names matching `[protocol.methods]` in `tabd`.

## Architecture Overview (`src/`)

- `protocol.ts`: Wire types matching `tabd-protocol` (`LspClientSignal`, `LspNotification`, `WireSuggestion`, `WirePlan`, `StatusSnapshot`, `SafetyFlag`), configurable method names, and patch/coordinate helpers.
- `sync.ts`: Tracks active editor focus, selections/multi-cursor count, `visibleRanges`, `Undo`/`Redo`/`External` edit classifications, auto-closed bracket/quote heuristics (`EditorInsertedText`), and diagnostics forwarding.
- `inlineProvider.ts`: `vscode.InlineCompletionItemProvider` for `GhostText`, word-accept slicing, and `Shown`/`Accepted`/`PartiallyAccepted`/`Rejected`/`UndoneAfterAccept` outcome hooks.
- `diffRenderer.ts`: `TextEditorDecorationType` management for `InlineDiff`, `Jump` hints, and `SafetyFlag` warnings.
- `planView.ts`: Plan step navigation, `tabd-plan-diff://` virtual document provider for `vscode.diff` cross-file previews, and the mandatory diff-review guard before bulk `acceptPlan`.
- `commands.ts`: VS Code command handlers including 2-step jump, word-accept, double-press `demandWiden`, and status modal.
- `extension.ts`: Extension lifecycle, stdio `LanguageClient` launching `tabd lsp`, notification handlers, context keys, consent modal, and status bar updates.
