# Ultimate tab completion: research and spec

Dec 6, 2026 · @Jeff Zhu

## Summary

This spec proposes **Tabd**, a local daemon that gives any editor Cursor-style next-edit prediction from any model. Its working hypothesis is that much of what makes Cursor Tab good is engineering around the model, which can be reproduced in the open. That hypothesis is untested: nothing here has been compared against Cursor, and the evidence that exists says model tuning matters a great deal. With stock models, expect Tabd to trail Cursor on suggestion quality until it is tuned on real editing traces.

- **Cursor's sauce:** a small model that predicts the next edit and the next cursor position, cache-aware prompts, a pre-computed follow-up suggestion, and training on live accept and reject signals. Supermaven, bought in November 2024, is the only acquisition that fed it.
- **What is now open:** Apache-2.0 next-edit models from three projects (Zed's Zeta 2.1, Sweep, Instinct), Zed's prompt library, and a documented next-edit protocol from Copilot's language server.
- **What Tabd adds:** file-wide and cross-file edit plans built from cheap rule-generated sites batched into one prompt, an on-demand key that widens from function to file, a fast and deep model cascade, pause-based triggering, and security rules for what may leave the machine. A locally learned filter and workspace-wide requests are deferred until there is evidence for them.
- **What the prototypes showed:** with type-through caching, 66 to 79% of suggestion displays needed no model call; emitting changed spans cut output tokens by three quarters against rewriting a 60-line window, a larger window than the default; recent edit history supplied more of the identifiers a change needed than any retrieval method on the per-hunk average, though not on the pooled average.
- **What cannot be copied:** Cursor's training loop over 400 million daily requests. Tabd's answer is local trace logging and optional fine-tuning of open models.
- **Largest open risk:** quality and latency are unmeasured. The only real-model test was small and easy, no backend has been timed through its real API, and there is no comparison with Cursor. Phase 1 exists to measure these before anything else is built.

## Cursor's special sauce

Cursor Tab's edge is a system, not one model: a small custom model that predicts the next edit and the next cursor location, wrapped in aggressive caching and trained on live accept and reject signals. Only one acquisition, Supermaven, bears on it.

### Acquisitions

| Company | Date | What it did | Bearing on Tab |
| --- | --- | --- | --- |
| [Supermaven](https://techcrunch.com/2024/11/12/anysphere-acquires-supermaven-to-beef-up-cursor) | Nov 2024 | Fast long-context code completion, founded by Tabnine creator Jacob Jackson | Direct. Jackson co-wrote both later Tab engineering posts |
| [Koala](https://techcrunch.com/2025/07/18/cursor-snaps-up-enterprise-startup-koala-in-challenge-to-github-copilot/) | Jul 2025 | CRM startup; engineers joined an enterprise team | None |
| [Growth by Design Talent](https://cdnfinance.technews.tw/2026/01/04/cursor-acquires-four-companies-in-h2-2025) | Second half of 2025 | Recruiting firm. Reported by one secondary source only | None |
| [Graphite](https://fortune.com/2025/12/19/cursor-ai-coding-startup-graphite-competition-heats-up/) | Dec 2025 | Code review and stacked pull requests | None |
| [Continue](https://thenewstack.io/cursor-acquires-continue-coding/) | Jun 2026 | Open-source coding assistant; product discontinued | No evidence of a link |
| [Firetiger](https://cursor.com/blog/firetiger) | Aug 2026 | Agents that monitor software in production | None |

Anysphere itself was bought by SpaceX for $60B in an all-stock deal that closed in August 2026, and the Cursor app was [renamed Grok Build](https://thenewstack.io/spacex-cursor-grok-build/) around 30 November 2026. Tab keeps its name inside it.

### What Supermaven brought

- **Edit-sequence training.** Supermaven trained on the sequence of edits to a codebase, similar to a git diff, instead of static files ([launch post](https://supermaven.com/blog/introducing-supermaven)).
- **Very long context, cheaply.** It claimed a 300,000-token window at the cost of a 4,000-token Transformer, later 1 million tokens with the [Babble model](https://supermaven.com/blog/announcing-supermaven-1.0). The architecture was never published.
- **Latency as the product.** Its own test measured 250 ms against 783 ms for Copilot at the time. This is a vendor-run figure.
- Supermaven was [shut down in November 2025](https://supermaven.com/blog/sunsetting-supermaven) with its features folded into Tab. No public source says which Supermaven component landed in which Tab release.

### What Cursor has confirmed about Tab

| Technique | Detail | Source |
| --- | --- | --- |
| Next-edit, not next-token | The model rewrites a region near the cursor and predicts where the cursor goes next | [Problems 2024](https://cursor.com/blog/problems-2024) |
| One fused model for edits and jumps | Fusion cut p50 server latency from 475 to 260 ms and grew context from 5,500 to 13,000 tokens | [Tab update, Jan 2025](https://cursor.com/blog/tab-update) |
| Cross-file suggestions | Added in version 0.50, with syntax-highlighted suggestions | [Changelog 0.50](https://cursor.com/changelog/0-50) |
| Small sparse model, long prompt, short output | Cost is dominated by reading the prompt, so cache reuse matters more than decode speed | [Lex Fridman #447](https://lexfridman.com/cursor-team-transcript/) |
| Cache-aware prompts and cache warming | Prompts are laid out so the model's cache is reused between keystrokes, and warmed while the user types | Lex Fridman #447 |
| Speculative next suggestion | The follow-up suggestion is computed as if the current one will be accepted, so the next Tab is instant | Lex Fridman #447 |
| Online reinforcement learning | Reward on accept, penalty on reject, zero for silence. 21% fewer suggestions, 28% higher accept rate, a new checkpoint every 1.5 to 2 hours, over 400M requests a day | [Tab RL, Sep 2025](https://cursor.com/blog/tab-rl) |

Cursor's stated context for Tab is recent edits, surrounding code and linter errors ([Tab docs](https://docs.grok.com/build/agents-window/help/ai-features/tab)).

### What third parties have observed

These come from one [traffic-capture write-up](https://rce.pages.dev/2026/01/31/cursor-reverse-notes-1) and are unverified by Cursor.

- Requests carry the current file, recently edited ranges and recently visited documents. Responses are line-range replacements.
- Server configuration showed a 70 ms server debounce and a 50 ms client debounce.
- Suppression rules drop suggestions that revert the user's change, repeat a recently rejected edit, or duplicate the following line.
- Every suggestion's fate (accept, reject, partial accept) is reported back, which is the signal the reinforcement-learning loop needs.

### What stays unknown

Model size, base model, and the prompt and diff-history format are unpublished. How much of Cursor's edge comes from its trained model and how much from the surrounding engineering is not known. The public evidence points to training mattering a lot: Cursor's reinforcement-learning loop raised accept rate 28%, and in [Sweep's own benchmark](https://blog.sweep.dev/posts/oss-next-edit) a tuned 7B model scored 81% against 56% for the untuned base model. The engineering can be reproduced; the training loop over hundreds of millions of daily signals cannot.

## Prior art

Every serious next-edit system has converged on the same shape: related snippets, then edit history, then the current file with a marked editable window and a cursor marker. None uses fill-in-the-middle for next-edit. Open models from three projects and one open prompt library make the format reproducible today.

### Systems

| System | Edit history | Editable window | Output format | Reusable piece |
| --- | --- | --- | --- | --- |
| [Zed Zeta 2.1](https://zed.dev/blog/zeta2-1) | Unified diffs, up to 10 events, merged within 8 lines | About 350 tokens plus 150 of context, syntax-aware | Only the span between numbered markers | Open 8B model, and the [zeta\_prompt](https://github.com/zed-industries/zed/tree/main/crates/zeta_prompt) crate with Python bindings |
| [Copilot next edit suggestions](https://github.blog/ai-and-ml/github-copilot/evolving-github-copilots-next-edit-suggestions-through-custom-model-training/) | Unified diffs, up to 25 entries under 1,000 tokens | 2 lines above, 5 below | Anchored patches in the [Dec 2026 unified model](https://arxiv.org/abs/2611.33314) | [Language server protocol](https://github.com/github/copilot-language-server-release) with edit and jump kinds |
| [Sweep next-edit](https://blog.sweep.dev/posts/oss-next-edit) | Original, current and updated pseudo-files | 10 lines above, 10 below | Rewritten window | Open [1.5B and 7B models](https://huggingface.co/sweepai/sweep-next-edit-v2-7B) |
| [Inception Mercury](https://docs.inceptionlabs.ai/capabilities/next-edit) | Diff history tag | 10 to 15 lines recommended | Rewritten window, about 1,000 tokens per second | Hosted next-edit endpoint |
| [Continue Instinct](https://huggingface.co/continuedev/instinct) | Diffs | 1 line above, 5 below | Rewritten window | Open 7B model |
| [llama.vim](https://github.com/ggml-org/llama.vim) | Ring buffer of recent chunks | Insert at cursor | Fill-in-the-middle | Result cache, speculative post-accept request, cache prewarming |

The open models (Zeta 2.1, Sweep's two sizes, and Instinct) are all Apache-2.0. Instinct's maker, Continue, was acquired and its product discontinued in June 2026, so Instinct may not be maintained. Vendor benchmarks disagree with each other, so Tabd must rank models on its own harness.

### Findings that shape the design

- **Shrinking the output is the largest latency lever.** Zeta 2.1's marker spans cut output from about 270 to 90 tokens and p50 from 189 to 136 ms. Copilot's anchored patches cut output tokens 59%.
- **Copying the input speeds decoding.** Cursor reports about 13x from feeding original code as the draft in [speculative edits](https://cursor.com/blog/instant-apply). N-gram speculation plays the same role for open models.
- **Window rewrite suits untuned models.** General models produce a rewritten window more reliably than a unified diff ([CursorCore](https://arxiv.org/html/2410.07002v3)).
- **Jumps are a separate skill.** Copilot runs a [dedicated location model](https://code.visualstudio.com/blogs/2026/02/26/long-distance-nes) that outputs a line number or a path and line.
- **Retrieval helps and hurts in equal measure.** It improves about 20% of completions and degrades about 20%, so retrieving selectively gives up to 70% speedup ([Repoformer](https://arxiv.org/html/2403.10059v2)).
- **Showing less raises trust.** JetBrains' 2.5 MB filter model runs in 1 to 2 ms and [raised acceptance about 50%](https://blog.jetbrains.com/ai/2025/03/ai-code-completion-less-is-more/). Reading suggestions consumes [22.4% of session time](https://ar5iv.labs.arxiv.org/html/2210.14306).
- **Real editing sessions beat commit data for training**, and explicit no-edit examples are needed ([GitHub](https://github.blog/ai-and-ml/github-copilot/evolving-github-copilots-next-edit-suggestions-through-custom-model-training/)).
- **Static benchmarks barely predict preference.** Correlation with in-the-wild choice is at most 0.1 ([Copilot Arena](https://arxiv.org/html/2502.09328v1)).
- **Stale predictions are rebased, not discarded.** Zed interpolates a pending prediction over subsequent typing and replaces it only if the new one is better.

No published source gives a latency-versus-acceptance curve or absolute acceptance rates; only relative changes are public.

## Goals and non-goals

The engine, working name **Tabd**, is one local daemon that any editor can talk to and any model can power. These targets are proposals to tune against the replay harness, not measured results.

| Goal | Target |
| --- | --- |
| Latency clock | Starts at the pause or event that triggers a request and stops at render. The trigger's own wait is reported separately |
| Latency, suggestion already cached | Under 20 ms |
| Latency, fresh model call | No target yet. Set per backend class after timing each through its real API in phase 1. Reference points: Zed reports a 136 ms median for hosted Zeta 2.1; the prototype's local-model profile gave an 813 ms median with span output |
| Share of suggestion displays served with no model call | Over 40% during repetitive edits |
| Scope of a suggestion | Insert at cursor, rewrite near cursor, jump elsewhere in file, jump across files |
| Editors | Neovim and VS Code first. Other editors are possible through the same daemon and unproven |
| Backends | Any OpenAI-compatible endpoint, Anthropic, Ollama and llama.cpp, OpenRouter, FIM-only endpoints, and Copilot or Claude plans through their SDKs as model sources only |
| Privacy | Fully local operation is a first-class mode; nothing leaves the machine except prompts to a hosted backend the user chose |

Non-goals:

- Chat, agents or multi-file task execution. Tabd predicts the next few seconds of editing, nothing longer.
- Training a frontier model. Tabd must work well with stock models and improve further with tuned ones.
- Replacing the editor's own LSP completion menu. Tabd coexists with it.

## Architecture

Tabd is one daemon per workspace. Editors are thin clients that forward events and render suggestions; models are interchangeable adapters. All intelligence that Cursor keeps in its client and server lives in the daemon.

&#91;embedded content: Tabd architecture · editors, daemon components, backends\]

Editors only forward events and draw suggestions; every component that decides what to predict lives in the daemon, so behaviour is the same in every editor and with every model.

No open project combines all three properties today: copilot-language-server serves many editors with next-edit and jumps but one backend, [cursortab.nvim](https://github.com/leonardcser/cursortab.nvim) has next-edit and pluggable backends but one editor, and Tabby's agent serves many editors against one server type.

### Components

| Component | Responsibility |
| --- | --- |
| Editor client | Sends document changes, cursor moves, focus, diagnostics and visible ranges. Renders ghost text, inline diffs and jump hints. Reports each suggestion's fate |
| Session state | Holds a mirror of every open document, kept in sync incrementally |
| Edit history | Merges keystrokes into logical edit events and keeps a bounded ring of them |
| Context engine | Recently viewed files, lexical index, symbol definitions, diagnostics |
| Planner | Decides whether to request, what kind of prediction to ask for, and which model tier to use |
| Prompt builder | Lays out the prompt in a cache-stable order for the chosen backend's format |
| Backend adapters | One per provider class; each declares its capabilities |
| Stream processor | Parses the model's output as it arrives, diffs it against the document, emits stable edits early, cancels early |
| Suggestion cache | Type-through reuse, speculative post-accept predictions, rebasing of stale predictions |
| Filter | Scores each candidate and suppresses low-value ones |
| Trace log | Records every event and outcome locally for replay and tuning |

### Design rules

1. **The daemon owns document state.** Clients never build prompts. The one exception is the optional HTTP endpoint, which is a plain model proxy. This keeps behaviour identical across editors.
2. **Every backend is described by capabilities, not by name.** The planner picks a prompt format and output mode from what the backend can do.
3. **Everything is cancellable.** A superseded request is cancelled within one event-loop turn unless the cache can still use its result.
4. **The trace log is the training set.** The same records drive the replay harness, filter tuning, and optional model fine-tuning.
5. **Implementation language: Rust or Go, single static binary.** The prototypes are Python for speed of iteration only.

## Core algorithms

Tabd runs thirteen algorithms. Nine reproduce published techniques; four are new proposals, marked as such, and are unproven beyond the prototypes.

### 1. Edit event coalescing

Keystrokes are merged into logical edit events, because the model needs to see intent and not individual characters.

- Merge consecutive changes in the same file that touch lines within 8 of each other and arrive within about 1 second.
- Close the event on a pause, a far jump, or a file switch.
- Drop events that cancel out, such as typing then deleting.
- Keep the last 10 to 16 events under a 1,000 to 2,000 token budget, oldest evicted first.
- Store before and after snapshots so each event can be rendered as a unified diff or as before and after blocks, whichever the backend's format wants.

### 2. Context selection: history first, then selective retrieval

Recent edits get budget first because they are cheap and dense, then retrieval fills the rest. The evidence for this order is mixed. In the context prototype, 1,000 tokens of edit history supplied 43% of the new identifiers a change needed, averaged per change. Pooled over all identifiers, history supplied 25% against 36% for BM25 at 3,000 tokens, because history helps small edits far more than large ones. So history is capped, not unlimited. The test also used earlier hunks of the same commit as a stand-in for real edit history, and measured identifier coverage, not prediction quality.

1. Current file window around the cursor.
2. Edit history.
3. Diagnostics near the cursor or caused by the last edit.
4. Chunks ranked by BM25 from the ring of recently viewed and edited files.
5. Whole-workspace BM25 and symbol definitions, only when the planner's retrieval gate says so.

The gate skips step 5 when the cursor sits inside a region whose identifiers are all already in context. Sections are packed by priority, cut at line boundaries, and emitted in a deterministic order.

### 3. Cache-stable prompt layout

Sections are ordered from slowest-changing to fastest-changing so consecutive requests share a long prefix: instructions, retrieved chunks, closed edit events, current file, then the edit still in progress and the cursor block last. Two rules keep the early sections still. Retrieved chunks change only when the active file changes or after a long idle, never on a timer during typing. Edit history is append-only, and eviction drops the oldest half in one step so the prefix moves rarely. The benefit is unproven: prototype prompts were 300 to 500 tokens, below the 512 and 1,024-token minimums at which providers cache, and shared only 36 to 67% of their prefix.

### 4. Marker-span output

The editable window, about 16 lines by default, is pre-split into blocks of about 6 lines separated by numbered markers. The model returns only the start marker, the new content, and the end marker for each span it changes; repeating a marker means no edit. This follows Zeta 2.1's format, which uses blocks of 6 to 16 lines snapped to syntax.

- Output shrinks to the changed lines, which is where latency goes.
- Several spans in one response give several edits in one prediction.
- Markers can sit in regions far from the cursor or in other files, which is what makes file-wide and cross-file prediction a formatting problem and not a new model.
- Fallback for general chat models that handle markers poorly: rewrite one window, with the original window supplied as a predicted output where the backend supports it.

### 5. Streaming diff with early emit and early stop

The stream processor diffs the output against the document as tokens arrive.

- A hunk is emitted to the editor once the stream has re-synchronised with the original for 2 lines after it.
- Generation is cancelled on accept, on contradiction by the user's typing, and once the last expected span has closed. Stopping merely because the output matches the original so far is not used: in the prototype it cut off real edits further down.
- Line-level diff is refined to word and character level inside changed lines for rendering. Histogram diff is preferred over Myers for code.
- Each result is classified: insertion at the cursor renders as ghost text, a change near the cursor as an inline diff, and a change elsewhere as a jump hint followed by the edit.

### 6. Type-through and rebase

A pending prediction survives further typing whenever the user's text is still on the path from the old text to the predicted text.

- If the user types characters the suggestion was about to insert, the remainder is served with no model call.
- An in-flight request whose answer could still apply is kept, but dropped the moment its stream copies unchanged a line the user has since edited. Without that check, kept requests were wasted more often than reused in the prototype.
- A newer prediction replaces an older one only if it is better after both are rebased onto the current buffer.

### 7. Speculative follow-up

When a suggestion is shown, Tabd immediately requests the prediction for the state the document would be in after acceptance, so the follow-up has a head start. Depth is fixed at 1: a second level never fired in the prototype. The follow-up only feels instant when the backend answers within the user's reaction time, about 300 ms, which requires span output and a fast model. It is discarded on reject.

### 8. Edit propagation plan (new)

This is the feature that makes one manual change ripple across a file and into other files. After each closed edit event:

1. **Generate candidate sites without a model.** Four rules run in under a few milliseconds: remaining occurrences of a renamed identifier, call sites of a function whose signature changed, other places where the same token-level replacement applies, and diagnostics caused by the edit. Lines sharing identifiers with the edit fill the remaining slots.
2. **Batch the sites into one prompt.** Each candidate site, in this file or another, becomes a marker block with a few lines of context and its path.
3. **Ask the model once.** It returns an edit or a no-change for every site.
4. **Queue the results as a plan.** The nearest edit is shown first. Each Tab applies one edit and jumps to the next; cross-file steps show the target path before the jump. A separate key accepts the remaining steps, but only after showing every diff.
5. **Invalidate on divergence.** A step is dropped when any line of its site has changed since the plan was built. The whole plan is rebuilt when the user edits the change being propagated, for example renames the identifier again, or rejects two steps in a row. Remaining steps are re-anchored by content, not line number.

The evidence for this algorithm is a proxy and it has never been run end to end with a model. In the prototype, a candidate counted as a hit if it fell within 2 lines of any other hunk of the same commit. On that measure the rules scored 70% at first try when one fired, but one fired on only 30% of edits. Over all edits, rules plus the shared-identifier fallback reached 40% at first try against 32% for the fallback alone, so the rules add about 7 points. The diagnostics rule was not evaluated and the signature rule fired only 15 times. Whether a model's no-change answers filter the remaining wrong sites is the first thing to test.

### 9. Model cascade (new)

Two tiers run side by side.

- **Fast tier:** a small next-edit model answers cursor-local predictions within the latency target.
- **Deep tier:** a larger model builds propagation plans and answers on-demand requests in the background, with a budget of 1 to 3 seconds.

The fast tier's result is shown at once. In the first releases the deep tier never replaces a visible suggestion: it only fills an empty slot or builds a plan. Replacing a visible suggestion with a better one is deferred until user testing shows it helps more than it distracts.

### 10. On-demand completion

A keybinding forces a prediction at any time. A forced request differs from an automatic one in five ways.

| Aspect | Automatic | On demand |
| --- | --- | --- |
| Debounce and filter | Applied | Bypassed; something is always returned or an explicit "no edit" shown |
| Scope | Blocks near the cursor | Enclosing function, or the selection if there is one |
| Model tier | Fast | Deep |
| Output cap | About 64 to 128 tokens | 512 tokens or more |
| Alternatives | One | Cycle through several |

Pressing the key twice widens the scope to a file-wide propagation plan. A third press for workspace scope is deferred until file-wide plans are proven.

### 11. Show or suppress filter

Fewer, better suggestions win. The filter runs in three stages.

1. **Hard rules:** drop suggestions that are whitespace-only, revert the user's last change, repeat a recently rejected edit, or duplicate the following lines.
2. **Scored features:** mid-identifier cursor, text after the cursor, time since last edit, typing speed, recent accept and reject counts, suggestion length, whether the user just deleted text.
3. **Local learning (new):** a small gradient-boosted model is retrained on the user's own trace log. The display threshold comes from a reward of the form Cursor describes: show only when the estimated accept probability exceeds the cost ratio, 25% by default.

The prototype implements stages 1 and 2 with placeholder weights, which are unvalidated. Stage 3 is deferred until real traces exist. One caution from the literature: JetBrains' filter raised acceptance but showed a small, non-significant drop in total completed code, so the filter is judged on retained characters, not accept rate.

### 12. Cache warming and token boundaries

- On file focus and during typing pauses, Tabd sends a zero-output request so the backend's prompt cache holds the stable prefix before the real request arrives.
- When the cursor sits mid-token, the prompt backs up to the token start and the answer must begin with the characters already typed. Backends with grammar or prefix constraints enforce this; on the rest, Tabd discards any answer that does not.

### 13. Trigger policy: pauses and events, not keystrokes

The model is asked when the user pauses or finishes something, not on every key. While the user is typing, only the cache answers.

- **Pause trigger:** request after a typing pause. The pause length adapts to the user's own rhythm, about twice their median gap between keys, bounded to 150 to 500 ms, and is longer mid-identifier than at a word boundary.
- **Event triggers, no wait:** a suggestion was just accepted, an edit event just closed, the cursor jumped, a new line was started, a diagnostic appeared, or the demand key was pressed.
- **Never mid-burst:** no model request while keys are arriving faster than the pause length. Type-through still serves any pending suggestion instantly.
- **Three presets:** eager (every key, for fast local models), balanced (the default), and frugal (pause of 300 ms or more, for metered APIs).

The adaptive pause described here has not been tested; the prototype tested fixed pauses only. On a fast mock backend, a 300 ms pause cut requests by 64% and input tokens by 63% against a 150 ms mid-word and 50 ms boundary delay, and saved fewer keystrokes: 959 still typed against 639. On a slow backend with span output the same trade held. Only with full-window rewrite on a slow backend was the pause nearly free. Speculative follow-ups, warming requests and plan requests add calls on top, so each backend also has a requests-per-hour cap, and Tabd shows the running count.

### Failure handling and known gaps

These cases are specified here because the prototypes exposed them or because every real editor produces them. None is implemented.

| Case | Rule |
| --- | --- |
| Malformed or truncated model output | Discard the whole answer. A span is applied only if both its markers arrived and are in order. Never apply a partial span |
| Output cap reached mid-span | Treat as truncated and discard. The cap for span output is 160 tokens, above Zeta 2.1's reported 90-token mean |
| Auto-closed brackets and quotes | Known defect: the prototype's type-through check does not recognise text the editor inserts ahead of the cursor. Needs an editor-inserted-text signal from the client |
| Multi-span prediction completed out of order | Known defect in the prototype. Each span must be tracked separately |
| User deletes more than the predicted edit removes | Known defect: the prototype's check is too lenient and would restore the text. The check must fail closed |
| Undo and redo | Undoing an accepted suggestion counts as a reject. No request fires on undo or redo |
| Format-on-save and edits from other tools | Treated as external edits: pending suggestions and plans touching those lines are dropped, and the change is not recorded as user intent |
| Multiple cursors | Suggestions are off while more than one cursor is active |
| Completion menu open | The editor's menu owns Tab. Tabd's suggestion stays visible and takes Tab only when the menu is closed, or uses a separate key |
| Position encoding | Offsets are negotiated with the client as LSP requires, UTF-16 by default, and converted once at the boundary |
| Cross-file step in an unopened file | Read from disk, hash the content, and apply only if the hash still matches when the user accepts |
| Large, generated or ignored files | No prediction in files over a size limit, in generated files, or in ignored paths |
| Remote and SSH editing | The daemon runs on the machine that holds the files |
| Very large repositories | The whole-workspace index is optional; the recently-viewed ring alone must be enough to work |

### New versus borrowed

| Algorithm | Origin |
| --- | --- |
| 1 coalescing, 3 cache-stable layout, 4 marker spans, 5 streaming diff, 6 type-through, 7 speculative follow-up, 12 warming | Zed, Copilot, Cursor, llama.vim |
| 10 on-demand trigger, 13 pause and event triggers | Common practice in Copilot, Zed and Neovim plugins |
| 2 history-first budget with a retrieval gate | Adapted from Repoformer's selective retrieval |
| 8 edit propagation plan | New: rule-generated sites batched into one marker-span prompt |
| 9 model cascade | New |
| 11 locally learned filter threshold | New as a local, per-user loop; the reward shape is Cursor's |

## Backends and tuning

Five adapter classes cover every provider. Tabd always makes its own predictions: a Copilot or Claude subscription is used only as a source of models, never as a relay for another product's autocomplete. Each adapter declares capabilities, and the planner chooses the prompt format and output mode from them. API details below were read on 6 December 2026.

### Adapter classes

| Class | Providers | Output mode | Latency features used |
| --- | --- | --- | --- |
| Native next-edit | Local Zeta 2.1, Sweep next-edit, Instinct through llama.cpp, Ollama or vLLM; [Inception](https://docs.inceptionlabs.ai/capabilities/next-edit) hosted | The model's own trained format | Server cache reuse, n-gram speculative decoding |
| Native fill-in-the-middle | [llama.cpp /infill](https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md), Ollama with a suffix, Mistral Codestral, DeepSeek | Insert at cursor only | Cache reuse; extra-context chunks sent as a stable prefix |
| Chat with predicted outputs | OpenAI gpt-4.1 family, Fireworks, Cerebras | Window rewrite with the original window as the prediction | [Predicted outputs](https://developers.openai.com/api/docs/guides/predicted-outputs.md) |
| Chat with prompt caching | Claude, newer GPT models, anything via OpenRouter | Marker spans | Explicit cache breakpoints, zero-output warming |
| Agent SDK | GitHub Copilot SDK, Claude Agent SDK | Marker spans, from Tabd's own prompt | One turn, no tools; a kept-alive session to avoid start-up cost |

### Provider notes

- **Claude:** the fastest current model is claude-haiku-5-5. Prefilling the assistant turn is rejected on current models, so output shape is set by instructions and stop sequences. [Prompt caching](https://platform.claude.com/docs/en/build-with-claude/prompt-caching) needs a 512-token minimum prefix and supports a zero-output warming request.
- **OpenAI:** predicted outputs work only on the gpt-4o and gpt-4.1 families through Chat Completions. Prompt caching is automatic from 1,024 tokens.
- **Ollama and llama.cpp:** llama.cpp is the most tunable backend, with default prompt caching, an indentation hint, a time cap on generation, and speculative decoding. Ollama needs keep-alive set so the model stays loaded.
- **OpenRouter:** sort providers by latency and pass a stable session id per workspace so [cache-sticky routing](https://openrouter.ai/docs/guides/best-practices/prompt-caching.md) applies.
- **Copilot:** Tabd does not use Copilot's autocomplete or next-edit suggestions. A Copilot plan is reached through the Copilot SDK, which exposes the plan's chat models; Tabd sends its own prompt and parses its own output.
- **opencode:** its server exposes an experimental stateless text-generation route but no raw completion passthrough was found. Tabd reads the same provider configuration conventions and calls providers directly; routing through opencode is an optional chat-class adapter.

### First-class SDK adapters: Copilot SDK and Claude Agent SDK

Both agent SDKs are supported as named adapters, by default for the deep tier, which builds plans and answers on-demand requests. Neither has been called from a prototype. The facts below come from vendor documentation read on 6 December 2026, partly through summarised fetches, and need confirming against the full pages before implementation.

|  | GitHub Copilot SDK | Claude Agent SDK |
| --- | --- | --- |
| What it is | The Copilot agent runtime as a library, in [public preview](https://docs.github.com/en/copilot/how-tos/copilot-sdk/authenticate-copilot-sdk/bring-your-own-key) | [Claude Code's agent loop and tools as a library](https://code.claude.com/docs/en/agent-sdk/overview) |
| Languages | TypeScript, Python, Go, .NET, Java | Python and TypeScript; other languages drive the CLI as a subprocess |
| Sign-in | A Copilot plan, or your own key for OpenAI, Anthropic, Ollama, Foundry Local or any OpenAI-compatible endpoint | An API key, or a cloud provider such as Amazon Bedrock |
| Role in Tabd | Deep tier on the user's Copilot plan and model list | Deep tier on Claude models |
| Fast tier counterpart | The same SDK with a kept-alive session, if it meets the latency target; otherwise a local model or a direct API | Claude API with prompt caching, called directly |

- **Why deep tier by default.** An agent runtime adds its own system prompt, tools and loop to every call. In this project's Haiku check, agent sessions used roughly 7,500 tokens per case, estimated from session totals, against about 670 for the bare prompt and answer. That is a rough figure from one harness, not a measurement of either SDK.
- **A Copilot-only user has no proven fast path.** The documented setup pairs the Copilot SDK for the deep tier with a free local model for the fast tier. Running the SDK as the fast tier, with a kept-alive session and no tools, is allowed in configuration and becomes the recommendation only if a latency test passes.
- **Copilot quota.** GitHub's [SDK billing page](https://docs.github.com/en/copilot/how-tos/copilot-sdk/features/usage-and-billing) reports token counts and a billing multiplier for every model call. Tabd records them, shows a running total, enforces a daily cap, and defaults SDK backends to the frugal trigger preset.
- **Claude plans.** Anthropic's [support article](https://support.claude.com/en/articles/15036540-use-the-claude-agent-sdk-with-your-claude-plan) of 30 October 2026 says Max, Ultra and Team plans include monthly API credits that work with an API key from a linked Console organisation. Tabd supports that route for both tiers. Tabd does not offer its own claude.ai login, which Anthropic's SDK documentation reserves for approved products.
- **How Tabd calls them.** One turn, Tabd's own system prompt, and no tools.
- **Deferred.** Giving the SDK agent read-only search tools for workspace-scope requests waits until file-wide plans are proven and the security rules below are in place.

```toml
[backend.deep]
adapter = "copilot-sdk"        # or "claude-agent-sdk"
model   = "auto"               # any model the user's plan or key exposes
tools   = "none"               # a read-only mode is deferred
max_turns = 1
```

### Capability descriptor

```toml
[backend.fast]
adapter      = "openai-compatible"     # or anthropic, ollama, llamacpp-infill, mistral-fim, inception, copilot-sdk, claude-agent-sdk
base_url     = "http://localhost:11434/v1"
model        = "zeta-2.1"
format       = "zeta2_1"               # zeta2_1 | sweep | instinct | marker-chat | window-rewrite | fim
fim_template = "auto"                  # looked up by model name, overridable
capabilities = { fim = false, predicted_output = false, prompt_cache = "implicit", warm = true }
context_tokens = 4096

[backend.deep]
adapter = "anthropic"
model   = "claude-haiku-5-5"
format  = "marker-chat"
```

### Tunable knobs

| Knob | Default | Effect |
| --- | --- | --- |
| Trigger policy | Balanced: adaptive pause of 150 to 500 ms plus event triggers. Eager and frugal presets | Cost and request rate against keystrokes saved |
| Editable window | 5 lines above, 10 below, snapped to syntax | Larger catches more, costs output tokens |
| Edit history | 10 events, 1,500 tokens | Intent signal |
| Retrieval budget | 1,000 tokens, gated | Cross-file knowledge |
| Output cap, automatic | 160 tokens for span output | Latency ceiling |
| Speculative follow-up | On, one level | Instant follow-ups against wasted requests |
| Propagation sites per prompt | 8 | Reach of file-wide and cross-file plans |
| Show threshold | 0.25 estimated accept probability | Fewer or more suggestions |
| Deep tier budget | 2 s | How long a plan may take |
| Per-language and per-path overrides | None | Disable or retune by file type |

Every knob is settable per backend and per language. Two kinds of preset set them in bulk: backend presets (local-small, hosted-fast, quality) choose window, budget and output cap, and trigger presets (eager, balanced, frugal) choose when to call the model.

### Tuning a model

The trace log exports directly to the Zeta and Sweep training formats. A user or team can fine-tune an open next-edit model on their own accepted, rejected and no-edit examples with LoRA, then point the fast tier at it.

## Editor integration

Tabd speaks the Language Server Protocol over stdio and mirrors the message shapes of the Copilot language server's next-edit methods, so custom clients stay thin. Whether existing plugins such as sidekick.nvim and copilot.el can be pointed at Tabd unchanged is untested, since they launch and sign in to Copilot's own server. Method names are configurable in case Tabd's protocol has to diverge.

### Protocol

The standard [inline completion request](https://microsoft.github.io/language-server-protocol/specifications/lsp/3.18/specification/) in LSP 3.18 covers ghost text only. There is no standard next-edit request. The de-facto one is [copilot-language-server's](https://github.com/github/copilot-language-server-release), whose message shapes Tabd adopts and extends so existing editor plugins can talk to it. Only the wire format is borrowed; no Copilot service produces Tabd's suggestions.

| Direction | Message | Purpose |
| --- | --- | --- |
| Client to Tabd | Standard document open, change, close | Incremental document sync |
| Client to Tabd | Focus, cursor move, visible range, mode change, diagnostics | Context signals |
| Client to Tabd | Standard inline completion | Ghost text for editors with no custom client |
| Client to Tabd | Suggest, with a reason: typing, manual, cycling, cursor move, post-accept | The unified request. Manual is the on-demand trigger |
| Tabd to client | Suggestion with a kind (completion, edit, jump) and a presentation (ghost text, diff, jump) | One envelope for every case |
| Tabd to client | Plan: an ordered list of suggestions across files (Tabd extension) | File-wide and cross-file propagation |
| Client to Tabd | Shown, accepted, partially accepted, rejected, ignored | Outcome signals for the cache, filter and trace log |

Clients skip suggestion kinds they do not understand, so a ghost-text-only client still works against a daemon that produces plans.

### Editors

| Editor | Ghost text | Next-edit and jumps | Plan |
| --- | --- | --- | --- |
| Neovim 0.12 | Built in through [vim.lsp.inline\_completion](https://neovim.io/doc/user/lsp.html); no plugin needed | Thin Lua plugin: extmark diffs, jump hint, two-step Tab. [sidekick.nvim](https://github.com/folke/sidekick.nvim) is the reference | Same plugin; quickfix list for cross-file steps |
| VS Code | Stable inline completion provider | The native next-edit rendering API is still proposed, so the extension draws diffs with decorations | Extension; peek view for cross-file steps |
| Zed | Built-in OpenAI-compatible [edit prediction provider](https://zed.dev/docs/ai/edit-prediction.md) pointed at Tabd's HTTP facade | Degraded: Zed builds its own prompt, so Tabd acts only as a model proxy and sees no document sync, edit history or outcomes | Not available until Zed exposes it |
| Emacs | Overlays | [copilot.el](https://github.com/copilot-emacs/copilot.el) already renders the Copilot next-edit method | Small package |
| JetBrains | Inline completion API | The API is insert-only; diffs need custom inlays | Plugin |
| Helix and others | Only where the editor supports inline completion; Helix core has none | Not available | Not available |

Tabd can also serve an OpenAI-compatible completions endpoint on localhost for Zed and similar tools. It is off by default, requires a bearer token, and is a plain model proxy: none of Tabd's context, caching or plan logic applies to requests that arrive this way.

### Interaction rules shared by all clients

- **Tab** accepts the visible suggestion. If the suggestion is elsewhere, the first Tab jumps and the second applies.
- **A word-accept key** takes the suggestion one word at a time.
- **Escape** rejects, and the rejection is recorded.
- **The demand key** forces a suggestion; a second press widens scope from function to file.
- **A plan key** accepts every remaining step of a plan after showing every diff.
- Typing never blocks. Rendering is always asynchronous.

## Security and privacy

Tabd reads a whole workspace, sends parts of it to a model, and proposes edits the user accepts with one key. These rules are requirements for phase 1, not later hardening.

| Risk | Rule |
| --- | --- |
| Secrets and private files reach a hosted model | Ignored files are excluded by default from context, the index and the trace log: anything matched by the repository's ignore rules, plus environment files, keys, certificates and credentials. Outgoing prompts are scanned for secret patterns and blocked on a match |
| Repository text steers the model's edits | Model output is only ever parsed as an edit inside a region Tabd offered; it is never executed and cannot name new files or commands. Retrieved text is marked as data in the prompt. This reduces the risk and does not remove it |
| A wrong or steered plan is applied in bulk | No bulk accept without showing every diff. Cross-file steps always show the target path and diff first. Suggestions that add URLs, shell commands or dependency changes are flagged |
| The trace log holds everything typed | Local only, never uploaded. Same ignore rules as context. Secret patterns redacted on write. 30-day retention by default and one command to purge. Can be turned off |
| Local endpoint abused by other processes or web pages | The HTTP endpoint is off by default, binds to loopback, requires a random bearer token, rejects browser origins, and is rate limited |
| Agent SDK tools read too much | No tools by default. Any future read-only mode is limited to the workspace minus ignored files |
| Runaway cost | Per-backend caps on requests per hour and tokens per day, with a visible counter. Reaching a cap falls back to cache-only |
| Unclear what leaves the machine | First use of a hosted backend in a workspace shows what will be sent and asks once. Local-only mode sends nothing |

### Terms to confirm before release

- [ ] Whether GitHub's terms allow the Copilot SDK to drive an autocomplete product, and at what quota cost.
- [ ] Whether Tabd may use a Claude plan session the user has already signed into, or only API keys.
- [ ] Whether reusing the Copilot language server's message shapes raises any licence issue. The protocol documentation is MIT-licensed.
- [ ] The licence and maintenance status of each open model at release time.

## Prototype results

Two Python prototypes, about 3,000 lines including 43 passing tests, support the cache layer on synthetic traces, give mixed evidence on context order, and overturned three assumptions. The engine prototype uses a scripted mock, so its numbers show mechanics, not suggestion quality; a separate check ran the span output format through Claude Haiku.

### Engine: caching and streaming

Three synthetic keystroke traces (a rename, an added parameter, a new function body), 5 timing seeds each, 1,740 keystrokes in total, mock backend at 100 ms to first token and 250 tokens per second with a 10% error rate.

| Configuration | Model requests | Keystrokes still typed | Suggestions accepted | Median wait for a fresh suggestion |
| --- | --- | --- | --- | --- |
| No cache | 700 | 1,375 | 26 | 810 ms |
| Type-through | 196 | 796 | 63 | 772 ms |
| Plus speculative next | 203 | 784 | 62 | 616 ms |
| Plus streaming early emit | 268 | 711 | 72 | 432 ms |

- With type-through on, 66 to 79% of all suggestion displays needed no model call.
- At 80 tokens per second with no cache, 801 of 816 requests were cancelled by the next keystroke and nothing was ever shown. Type-through is what makes slow backends usable at all.

### Engine: output format

Same traces at 300 ms to first token and 80 tokens per second, the profile of a local model.

| Output mode | Output tokens | Keystrokes still typed | Median wait |
| --- | --- | --- | --- |
| Rewrite a 60-line window | 16,129 | 1,168 | 1,543 ms |
| Changed spans only | 3,921 | 818 | 813 ms |
| Fill-in-the-middle | 419 | 1,080 | 399 ms |

The 60-line window is larger than the spec's 16-line default, so this overstates the saving. Capped at 20 lines the rewrite used 14,090 tokens, and at 10 lines 8,465, where 20 real edits fell outside the window. The mock is also equally accurate in every mode, which flatters span output; real models are less reliable at it than at rewriting. Fill-in-the-middle is cheapest but can only insert at the cursor.

### Context: what predicts the next edit

Measured on 1,121 changed hunks from the git history of flask, requests and zod. The score is the share of identifiers a change introduced, and that were not already near the cursor, that the context source supplied, averaged per hunk. Edit history here means the earlier hunks of the same commit in file order, a stand-in for real editing. The score measures identifier coverage, not whether a model would predict the edit.

| Context source | Within 1,000 tokens | Within 3,000 tokens |
| --- | --- | --- |
| Edit history plus retrieval, half the budget each | 0.485 | 0.565 |
| Edit history alone | 0.426 | 0.430 |
| BM25 over the workspace | 0.170 | 0.317 |
| Jaccard windows | 0.158 | 0.291 |
| Recently touched files only | 0.125 | 0.205 |
| Symbol definitions | 0.106 | 0.119 |

Pooled over all identifiers instead of averaged per hunk, the order reverses at 3,000 tokens: BM25 scores 0.356, edit history 0.251, and the two together 0.416. History helps small edits much more than large ones.

Indexing is not a constraint: on zod's 105,000 lines a cold build took 583 ms, a one-file update 0.3 ms at the median, and a combined query 25 ms at the 95th percentile, all in single-threaded Python.

### Context: where the next edit lands

Measured on 1,547 edits from 255 multi-hunk commits. A hit means the predicted location fell within 2 lines of any other hunk of the same commit, which is looser than predicting the actual next edit.

| Predictor | Hit at 1 | Hit at 3 | Hit at 5 |
| --- | --- | --- | --- |
| Rules, on the 30% of edits where one fired | 0.697 | 0.751 | 0.770 |
| Rules, then shared-identifier fallback, all edits | 0.398 | 0.517 | 0.560 |
| Nearest line sharing an identifier | 0.324 | 0.481 | 0.532 |
| Random line in the same file | 0.082 | 0.166 | 0.217 |

Over all edits the rules add about 7 points at first try over the shared-identifier baseline alone. The diagnostics rule could not be evaluated from git history, and the signature rule fired only 15 times.

### Engine: trigger policy

Waiting for a pause trades keystrokes saved for cost. Same traces and cache settings, span output, mock backend at 100 ms to first token and 250 tokens per second.

| Policy | Model requests | Input tokens, approximate | Keystrokes still typed of 1,740 | Suggestions accepted |
| --- | --- | --- | --- | --- |
| Every keystroke | 430 | 139,000 | 598 | 80 |
| 150 ms mid-word, 50 ms otherwise | 297 | 98,000 | 639 | 77 |
| 400 ms mid-word, 120 ms otherwise | 190 | 63,000 | 724 | 71 |
| Pause of 300 ms | 106 | 36,000 | 959 | 52 |
| Pause of 500 ms | 91 | 31,000 | 1,073 | 45 |

On a slow backend (300 ms to first token, 80 tokens per second) with span output, the trade was the same: a 300 ms pause cut input tokens by 53% and left 1,035 keystrokes typed against 818. Only with full-window rewrite was the pause nearly free, 26% fewer input tokens and 1,139 keystrokes against 1,140. The adaptive pause the spec proposes was not among the policies tested, and the simulated typist never hesitates mid-edit.

### Real model check: span output with Claude Haiku

Claude Haiku produced parseable span output on all 32 cases and did no worse than full-window rewriting, on a test that was small and easy. The 32 propagation-style cases were built from real commits in flask, requests and zod: the other hunks of a commit as recent edits, and a 20-line candidate region that either needed the remaining hunk (24 cases) or needed nothing (8 cases).

| Measure | Changed spans | Full window rewrite |
| --- | --- | --- |
| Output parsed as valid | 32 of 32 | 32 of 32 |
| Edit cases matching the real commit exactly | 13 of 24 | 10 of 24 |
| Edit cases left unchanged | 8 of 24 | 8 of 24 |
| Edit cases changed differently from the commit | 3 of 24 | 6 of 24 |
| No-edit cases correctly left alone | 8 of 8 | 8 of 8 |
| Total output characters | 4,966 | 25,033 |

- **Format-following was exercised only 16 times.** The other 16 span answers were a plain no-edit reply, which involves no markers.
- **Accuracy was modest.** 13 of 24 edits matched exactly and 8 were missed entirely. Mean text similarity to the real commit was 0.97 for spans and 0.96 for rewrites, against 0.944 for doing nothing.
- **The no-edit cases were easy.** They were random regions at least 15 lines from any change, not the identifier-sharing lookalikes a real plan would offer, so zero false edits says little about plan precision.
- **The edit cases were easy too.** The target always sat mid-region, every other hunk of the commit was already applied, the target shared an identifier with the recent edits, and the repositories are famous enough to be memorised.
- **Not a raw API test.** Haiku ran as a subagent, 8 cases per session, and latency was not measured.
- **Next test.** At least 200 cases through the raw API with lookalike negatives and randomised target position, reported as precision and recall.

### Assumptions the prototypes overturned

1. **Early stop on unchanged output is harmful.** It fired 5 to 10 times per run and half of those cut off a real edit below the cursor. Cancelling on accept and on contradiction already ends most streams.
2. **Keeping in-flight requests loses more often than it wins** unless a kept request is invalidated as soon as its stream goes stale.
3. **Speculative next is a head start, not instant.** Its median wait ranged from 280 ms on the fast mock to over 2 seconds on the slow one, and a second level of speculation never fired.

The prefix-stable prompt layout shared 36 to 67% of its prefix between consecutive requests against 23 to 41% for a layout with the file first, on prompts too small to be representative.

### Caveats

- Traces are synthetic and the simulated user always accepts a correct suggestion after 300 ms.
- Commit hunks only approximate real edit order, and identifier coverage only approximates usefulness.
- The jump rule for repeated patterns was extended once, to cover deletions, during development; no data was held out.
- Differences of a few percent between rows are within timing noise.

## Evaluation

Tabd is judged on retained keystrokes saved per unit of attention spent, measured by replaying real editing sessions. Static benchmarks are a smoke test only, since they correlate at most 0.1 with real preference.

### Metrics

| Metric | Definition | Why |
| --- | --- | --- |
| Retained characters per hour | Accepted characters still present 5 minutes later | The outcome that matters; acceptance alone rewards bad accepts |
| Accept rate and explicit reject rate | Per shown suggestion | Trust |
| Suggestions shown per minute | Count | Interruption cost |
| Perceived latency p50 and p90 | Triggering event to render, split by cache hit and fresh | Feel |
| No-model share | Suggestions served from type-through, chain or plan | Efficiency of the cache layer |
| Plan completion rate | Steps accepted over steps offered | Value of propagation |
| Next-location hit@1 and hit@3 | Whether the predicted site is where the user edits next | Jump quality |
| Tokens per retained character | Input and output | Cost |

### Replay harness

1. The trace log records every document change, cursor move, suggestion and outcome with timestamps, locally.
2. The harness replays a trace against any configuration with a virtual clock and a real or mock backend.
3. Each configuration is scored on balanced sets of accept, reject and no-edit moments, the approach GitHub describes for its own model.
4. A grader model scores suggestions that differ from what the user typed but may still be right.
5. Winners move to a live A/B between two local configurations, alternating by session.

A public seed set comes from open editing-session datasets and from commit histories, with the caveat that commit hunks only approximate real edit order.

### Baseline against Cursor

Parity with Cursor is a hypothesis until it is measured. The same scripted editing tasks are performed with Cursor Tab and with Tabd on each backend class, comparing keystrokes typed, time to finish, and suggestions shown and accepted. This runs at the end of phase 1 and again after each phase.

## Roadmap and open questions

Four phases. Measurement comes first, because every target and model choice in this spec depends on it.

| Phase | Delivers | Exit test |
| --- | --- | --- |
| 1. Core and measurement | Daemon with document sync, edit history, span output, streaming diff, type-through, pause and event triggers. Trace log and replay harness. Security rules. Zeta 2.1 and Sweep through llama.cpp or Ollama, plus one hosted model through its raw API. Neovim client | Latency measured per backend and targets set from it. A 200-case real-model test of span output. First side-by-side run against Cursor |
| 2. Reach | VS Code extension, chat-class adapters for Claude, OpenAI and OpenRouter, Copilot SDK and Claude Agent SDK adapters with quota tracking, on-demand key | Same behaviour across two editors and four backends. SDK latency measured |
| 3. Plans | Site generator, batched marker-span prompts, plan queue with invalidation, cross-file jumps, deep tier | A rename at a definition completes across files by Tab alone, with plan precision and recall reported |
| 4. Learning | Locally trained filter, fine-tuning recipe from trace exports | Filter raises retained characters per shown suggestion on the user's own traces |

Open questions:

- [ ] How far does Tabd with a stock model trail Cursor Tab on the same tasks, and how much of the gap does tuning on local traces close?
- [ ] What is the end-to-end latency of span output on each backend class through its real API?
- [ ] Do a model's no-change answers filter wrong plan sites well enough when the negatives are lookalikes?
- [ ] Is the Copilot SDK fast enough per call to power the fast tier from a Copilot plan, or only the deep tier?
- [ ] Does the cache-stable layout produce real cache hits once prompts exceed provider minimums?
- [ ] Which pause length gives the best trade between cost and keystrokes saved for real typists?
- [ ] Can the retrieval gate be a rule, or does it need a learned classifier?
- [ ] Is a shared, opt-in trace corpus worth building so the community can train an open Tab model on real sessions?

Deferred until evidence supports them:

- Deep-tier replacement of a visible suggestion.
- Workspace-scope requests and agent tools.
- The learned filter.
- Speculative follow-ups deeper than one level.
- Clients for JetBrains, Emacs and Helix.
- Symbol-definition and fused retrieval, which added little in the prototype.

## Sources

Links sit beside each claim above. The primary sources the design leans on most:

- Cursor: [Tab update](https://cursor.com/blog/tab-update), [online reinforcement learning for Tab](https://cursor.com/blog/tab-rl), [Problems 2024](https://cursor.com/blog/problems-2024), [instant apply](https://cursor.com/blog/instant-apply), [Supermaven acquisition](https://cursor.com/blog/supermaven), [Lex Fridman #447 transcript](https://lexfridman.com/cursor-team-transcript/)
- Supermaven: [launch](https://supermaven.com/blog/introducing-supermaven), [1.0 and Babble](https://supermaven.com/blog/announcing-supermaven-1.0), [sunset](https://supermaven.com/blog/sunsetting-supermaven)
- Zed: [edit prediction](https://zed.dev/blog/edit-prediction), [Zeta 2.1](https://zed.dev/blog/zeta2-1), [zeta\_prompt source](https://github.com/zed-industries/zed/tree/main/crates/zeta_prompt), [model card](https://huggingface.co/zed-industries/zeta-2.1)
- GitHub Copilot: [next-edit model training](https://github.blog/ai-and-ml/github-copilot/evolving-github-copilots-next-edit-suggestions-through-custom-model-training/), [inline suggestions model](https://code.visualstudio.com/blogs/2026/09/16/building-the-github-copilot-inline-suggestions-model-part-one), [long-distance suggestions](https://code.visualstudio.com/blogs/2026/02/26/long-distance-nes), [language server protocol](https://github.com/github/copilot-language-server-release)
- Other systems: [Sweep next-edit](https://blog.sweep.dev/posts/oss-next-edit), [Inception next-edit](https://docs.inceptionlabs.ai/capabilities/next-edit), [Instinct](https://huggingface.co/continuedev/instinct), [llama.vim](https://github.com/ggml-org/llama.vim), [cursortab.nvim](https://github.com/leonardcser/cursortab.nvim)
- Research: [CursorCore](https://arxiv.org/html/2410.07002v3), [Repoformer](https://arxiv.org/html/2403.10059v2), [JetBrains on filtering](https://blog.jetbrains.com/ai/2025/03/ai-code-completion-less-is-more/), [Copilot Arena](https://arxiv.org/html/2502.09328v1), [time spent verifying suggestions](https://ar5iv.labs.arxiv.org/html/2210.14306)
- Provider documentation: [OpenAI predicted outputs](https://developers.openai.com/api/docs/guides/predicted-outputs.md), [Claude prompt caching](https://platform.claude.com/docs/en/build-with-claude/prompt-caching), [llama.cpp server](https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md), [OpenRouter routing](https://openrouter.ai/docs/guides/routing/provider-selection)

Third-party observations of Cursor's wire traffic come from a single [reverse-engineering write-up](https://rce.pages.dev/2026/01/31/cursor-reverse-notes-1) and are unverified. The Copilot December 2026 paper was read as an abstract only.
