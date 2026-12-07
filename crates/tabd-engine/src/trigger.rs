//! Algorithm 13: Adaptive debounce, mid-burst suppression, zero-wait event triggers,
//! presets (`Eager`, `Balanced`, `Frugal`), and manual/demand-widen scopes.

use std::collections::VecDeque;

use tabd_core::{ByteOffset, ByteRange, Document, EditSource, Suggestion, SuggestionId, TriggerPreset};

const KEYSTROKE_GAP_WINDOW: usize = 32;
const DEFAULT_MEDIAN_GAP_MS: u64 = 150;
const DEMAND_WIDEN_WINDOW_MS: u64 = 2_000;

/// Event or timer reason initiating a trigger decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerReason {
    Pause,
    PostAccept,
    EventClosed,
    CursorJump,
    NewLine,
    DiagnosticAppeared,
    Manual,
    DemandWiden,
    Cycling,
    Warming,
}

/// Action emitted by [`TriggerPolicy`].
#[derive(Debug, Clone)]
pub enum TriggerAction {
    None,
    ServeCached(Suggestion),
    RequestFast {
        reason: TriggerReason,
        speculative_from: Option<SuggestionId>,
    },
    RequestDeep {
        reason: TriggerReason,
        scope: RequestScope,
    },
    WarmPrefix,
    InvalidateAndHide,
}

/// Requested editable scope for a completion/edit call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestScope {
    EditableWindow,
    EnclosingFunction,
    Selection(ByteRange),
    FilePlan,
}

/// Adaptive typing-cadence & zero-wait trigger policy.
pub struct TriggerPolicy {
    gaps_ms: VecDeque<u64>,
    last_key_ts_ms: Option<u64>,
    pause_deadline_ms: Option<u64>,
    last_manual_ts_ms: Option<u64>,
    recent_char_timestamps: VecDeque<u64>,
}

impl Default for TriggerPolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl TriggerPolicy {
    pub fn new() -> Self {
        Self {
            gaps_ms: VecDeque::with_capacity(KEYSTROKE_GAP_WINDOW),
            last_key_ts_ms: None,
            pause_deadline_ms: None,
            last_manual_ts_ms: None,
            recent_char_timestamps: VecDeque::with_capacity(32),
        }
    }

    /// Records a user edit keystroke, updates the rolling 32-gap median, and resets the
    /// pause deadline (`None` for `UndoRedo` / `External` / multi-cursor).
    pub fn on_keystroke(
        &mut self,
        now_ms: u64,
        preset: TriggerPreset,
        source: EditSource,
        multi_cursor_count: usize,
        is_mid_identifier: bool,
        is_newline: bool,
    ) -> Option<TriggerReason> {
        if multi_cursor_count > 1 || matches!(source, EditSource::UndoRedo | EditSource::External) {
            self.pause_deadline_ms = None;
            return None;
        }

        if let Some(prev) = self.last_key_ts_ms {
            let gap = now_ms.saturating_sub(prev);
            // Ignore long idle gaps (> 5s) when estimating active typing cadence.
            if gap > 0 && gap <= 5_000 {
                if self.gaps_ms.len() >= KEYSTROKE_GAP_WINDOW {
                    self.gaps_ms.pop_front();
                }
                self.gaps_ms.push_back(gap);
            }
        }
        self.last_key_ts_ms = Some(now_ms);
        if self.recent_char_timestamps.len() >= 32 {
            self.recent_char_timestamps.pop_front();
        }
        self.recent_char_timestamps.push_back(now_ms);

        // Zero-wait trigger on NewLine when not suppressed.
        if is_newline {
            self.pause_deadline_ms = None;
            return Some(TriggerReason::NewLine);
        }

        let pause = self.adaptive_pause_ms(preset, is_mid_identifier);
        if pause == 0 {
            self.pause_deadline_ms = None;
            Some(TriggerReason::Pause)
        } else {
            self.pause_deadline_ms = Some(now_ms.saturating_add(pause));
            None
        }
    }

    /// Evaluates whether the adaptive pause deadline has elapsed (`now_ms >= deadline`).
    pub fn poll_pause(
        &mut self,
        now_ms: u64,
        multi_cursor_count: usize,
        completion_menu_open: bool,
    ) -> Option<TriggerReason> {
        if multi_cursor_count > 1 || completion_menu_open {
            return None;
        }
        let deadline = self.pause_deadline_ms?;
        if now_ms >= deadline {
            self.pause_deadline_ms = None;
            Some(TriggerReason::Pause)
        } else {
            None
        }
    }

    /// Cancels any pending pause timer (e.g. on multi-cursor or explicit trigger).
    pub fn clear_pause_timer(&mut self) {
        self.pause_deadline_ms = None;
    }

    pub fn pause_deadline_ms(&self) -> Option<u64> {
        self.pause_deadline_ms
    }

    /// Returns `true` if the user is currently mid-burst (pause timer still pending in the future).
    pub fn is_mid_burst(&self, now_ms: u64) -> bool {
        self.pause_deadline_ms.is_some_and(|d| now_ms < d)
    }

    /// Rolling median inter-keystroke gap over the last 32 keystrokes.
    pub fn median_gap_ms(&self) -> u64 {
        if self.gaps_ms.is_empty() {
            return DEFAULT_MEDIAN_GAP_MS;
        }
        let mut sorted: Vec<u64> = self.gaps_ms.iter().copied().collect();
        sorted.sort_unstable();
        sorted[sorted.len() / 2]
    }

    /// Computes adaptive pause in milliseconds:
    /// `clamp(2 * median_gap_ms, 150, 500)`, scaled by `1.3x` if `is_mid_identifier`,
    /// then bounded by preset (`Eager` = 0, `Balanced` = adaptive, `Frugal` = `max(300, adaptive)`).
    pub fn adaptive_pause_ms(&self, preset: TriggerPreset, is_mid_identifier: bool) -> u64 {
        if preset == TriggerPreset::Eager {
            return 0;
        }
        let base = (self.median_gap_ms().saturating_mul(2)).clamp(150, 500);
        let scaled = if is_mid_identifier {
            ((base as f64) * 1.3).round() as u64
        } else {
            base
        };
        match preset {
            TriggerPreset::Eager => 0,
            TriggerPreset::Balanced => scaled,
            TriggerPreset::Frugal => scaled.max(300),
        }
    }

    /// Estimates recent typing speed in characters per second.
    pub fn typing_speed_cps(&self, now_ms: u64) -> f32 {
        let window_start = now_ms.saturating_sub(2_000);
        let count = self
            .recent_char_timestamps
            .iter()
            .filter(|&&ts| ts >= window_start)
            .count();
        (count as f32) / 2.0
    }

    pub fn ms_since_last_edit(&self, now_ms: u64) -> u32 {
        self.last_key_ts_ms
            .map(|t| now_ms.saturating_sub(t).min(u32::MAX as u64) as u32)
            .unwrap_or(1_000)
    }

    /// Evaluates a zero-wait event trigger (`PostAccept`, `EventClosed`, `CursorJump`,
    /// `DiagnosticAppeared`, `Manual`, `DemandWiden`), respecting multi-cursor suppression.
    pub fn on_zero_wait_event(
        &mut self,
        reason: TriggerReason,
        now_ms: u64,
        multi_cursor_count: usize,
        selection: Option<ByteRange>,
        has_deep_backend: bool,
    ) -> TriggerAction {
        if multi_cursor_count > 1 {
            return TriggerAction::InvalidateAndHide;
        }

        match reason {
            TriggerReason::Manual => {
                self.pause_deadline_ms = None;
                let is_second_press = self
                    .last_manual_ts_ms
                    .is_some_and(|t| now_ms.saturating_sub(t) <= DEMAND_WIDEN_WINDOW_MS);
                if is_second_press {
                    self.last_manual_ts_ms = None;
                    TriggerAction::RequestDeep {
                        reason: TriggerReason::DemandWiden,
                        scope: RequestScope::FilePlan,
                    }
                } else {
                    self.last_manual_ts_ms = Some(now_ms);
                    let scope = match selection {
                        Some(sel) if !sel.is_empty() => RequestScope::Selection(sel),
                        _ => RequestScope::EnclosingFunction,
                    };
                    TriggerAction::RequestDeep {
                        reason: TriggerReason::Manual,
                        scope,
                    }
                }
            }
            TriggerReason::DemandWiden => {
                self.pause_deadline_ms = None;
                TriggerAction::RequestDeep {
                    reason: TriggerReason::DemandWiden,
                    scope: RequestScope::FilePlan,
                }
            }
            TriggerReason::EventClosed => {
                if has_deep_backend {
                    TriggerAction::RequestDeep {
                        reason: TriggerReason::EventClosed,
                        scope: RequestScope::FilePlan,
                    }
                } else {
                    TriggerAction::RequestFast {
                        reason: TriggerReason::EventClosed,
                        speculative_from: None,
                    }
                }
            }
            TriggerReason::PostAccept
            | TriggerReason::CursorJump
            | TriggerReason::NewLine
            | TriggerReason::DiagnosticAppeared
            | TriggerReason::Pause
            | TriggerReason::Cycling => TriggerAction::RequestFast {
                reason,
                speculative_from: None,
            },
            TriggerReason::Warming => TriggerAction::WarmPrefix,
        }
    }
}

/// Checks if `cursor` in `doc` is immediately adjacent to `[a-zA-Z0-9_]` on left or right.
pub fn is_cursor_mid_identifier(doc: &Document, cursor: ByteOffset) -> bool {
    let text = doc.text();
    let bytes = text.as_bytes();
    let pos = cursor.0.min(bytes.len());
    let left = pos > 0 && is_ident(bytes[pos - 1]);
    let right = pos < bytes.len() && is_ident(bytes[pos]);
    left && right
}

fn is_ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}
