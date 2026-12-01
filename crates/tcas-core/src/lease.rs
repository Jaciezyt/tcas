//! Lease rules that need no I/O (leases.md sections 2, 4, 5, 6).

use serde::{Deserialize, Serialize};

use crate::relpath;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Edit,
    Bash,
    Wait,
    Cli,
    Grant,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Edit => "edit",
            Source::Bash => "bash",
            Source::Wait => "wait",
            Source::Cli => "cli",
            Source::Grant => "grant",
        }
    }

    pub fn parse(s: &str) -> Option<Source> {
        Some(match s {
            "edit" => Source::Edit,
            "bash" => Source::Bash,
            "wait" => Source::Wait,
            "cli" => Source::Cli,
            "grant" => Source::Grant,
            _ => return None,
        })
    }

    pub fn is_implicit(self) -> bool {
        matches!(self, Source::Edit | Source::Bash)
    }

    pub fn is_explicit(self) -> bool {
        matches!(self, Source::Cli | Source::Grant)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LeaseState {
    Active,
    Orphaned,
}

impl LeaseState {
    pub fn as_str(self) -> &'static str {
        match self {
            LeaseState::Active => "active",
            LeaseState::Orphaned => "orphaned",
        }
    }

    pub fn parse(s: &str) -> Option<LeaseState> {
        match s {
            "active" => Some(LeaseState::Active),
            "orphaned" => Some(LeaseState::Orphaned),
            _ => None,
        }
    }
}

/// Grace window for `/clear` replacement `session_start` to take over active
/// clean and directory leases left behind by `session_end(reason = "clear")`.
pub const CLEAR_HANDOFF_MS: i64 = 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionState {
    Active,
    Idle,
    Ended,
}

impl SessionState {
    pub fn as_str(self) -> &'static str {
        match self {
            SessionState::Active => "active",
            SessionState::Idle => "idle",
            SessionState::Ended => "ended",
        }
    }

    pub fn parse(s: &str) -> Option<SessionState> {
        match s {
            "active" => Some(SessionState::Active),
            "idle" => Some(SessionState::Idle),
            "ended" => Some(SessionState::Ended),
            _ => None,
        }
    }

    pub fn is_live(self) -> bool {
        !matches!(self, SessionState::Ended)
    }

    pub fn is_ended(self) -> bool {
        matches!(self, SessionState::Ended)
    }

    pub fn is_idle(self) -> bool {
        matches!(self, SessionState::Idle)
    }

    /// Timestamp when an ended session's `/clear` handoff grace window ends,
    /// or `None` if the session is not ended or its handoff window has elapsed.
    pub fn clear_handoff_until(self, ended_at: Option<i64>, now: i64, handoff_ms: i64) -> Option<i64> {
        if !self.is_ended() || handoff_ms <= 0 {
            return None;
        }
        let ended = ended_at?;
        if now.saturating_sub(ended) < handoff_ms {
            Some(ended.saturating_add(handoff_ms))
        } else {
            None
        }
    }

    /// Whether this ended session is inside its `/clear` handoff protection
    /// window, preserving active clean/directory leases pending `take_over`.
    pub fn in_clear_handoff(self, ended_at: Option<i64>, now: i64, handoff_ms: i64) -> bool {
        self.clear_handoff_until(ended_at, now, handoff_ms).is_some()
    }

    /// Whether this ended session is past its `/clear` handoff window, so any
    /// remaining `LeaseState::Active` leases must yield or be reclaimed.
    pub fn clear_handoff_expired(self, ended_at: Option<i64>, now: i64, handoff_ms: i64) -> bool {
        self.is_ended() && !self.in_clear_handoff(ended_at, now, handoff_ms)
    }
}

/// Whether an existing lease `(l_key, l_dir)` already covers a wanted path.
pub fn covers(l_key: &str, l_dir: bool, w_key: &str, w_dir: bool) -> bool {
    if l_dir {
        relpath::contains(l_key, w_key)
    } else {
        !w_dir && l_key == w_key
    }
}

/// The time limits of leases.md section 6 plus the `/clear` handoff grace
/// window, in milliseconds.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub explicit_idle_ms: i64,
    pub waited_grace_ms: i64,
    pub clear_handoff_ms: i64,
}

/// What the rules need to know about a lease.
#[derive(Debug, Clone, Copy)]
pub struct LeaseFacts {
    pub is_prefix: bool,
    /// The path lies in a git checkout, so "clean" means something.
    pub in_repo: bool,
    pub state: LeaseState,
    pub source: Source,
    pub acquired_at: i64,
    pub touched_at: i64,
    pub committed_at: Option<i64>,
}

/// What the rules need to know about the holder.
#[derive(Debug, Clone, Copy)]
pub struct HolderFacts {
    pub state: SessionState,
    /// When the session ended, if `state == SessionState::Ended`. Used to
    /// enforce the `/clear` handoff protection window for active leases.
    pub ended_at: Option<i64>,
    /// The holder has an edit call on this path or a Bash window in progress.
    pub busy: bool,
}

/// Inputs for the derived `stalled` predicate (leases.md section 6).
/// `stalled` is always derived from live facts, never an independent stored state.
#[derive(Debug, Clone, Copy)]
pub struct StalledFacts {
    pub lease_state: LeaseState,
    pub is_prefix: bool,
    pub in_repo: bool,
    pub dirty: bool,
    pub holder_state: SessionState,
    pub holder_last_seen_at: i64,
    pub holder_has_call: bool,
    pub holder_waiting: bool,
}

/// Pure single source of truth for whether a lease is currently stalled
/// (leases.md section 6, "停滞的租约").
pub fn is_stalled(f: &StalledFacts, now: i64, stalled_after_ms: i64) -> bool {
    f.dirty
        && !f.is_prefix
        && f.in_repo
        && f.lease_state == LeaseState::Active
        && f.holder_state.is_live()
        && now.saturating_sub(f.holder_last_seen_at) > stalled_after_ms
        && !f.holder_has_call
        && !f.holder_waiting
}

/// Whether a lease would be stalled if its file has uncommitted changes
/// (used to skip git queries for clearly non-stalled leases and to evaluate
/// just-committed leases in `post-commit`).
pub fn may_be_stalled(f: &StalledFacts, now: i64, stalled_after_ms: i64) -> bool {
    is_stalled(&StalledFacts { dirty: true, ..*f }, now, stalled_after_ms)
}

/// Timestamp when a stalled lease crossed the stall threshold, used only as
/// the event-deduplication watermark for `lease.stalled` / `lease.unstalled`.
pub fn stalled_since(holder_last_seen_at: i64, now: i64, stalled_after_ms: i64) -> i64 {
    holder_last_seen_at.saturating_add(stalled_after_ms).min(now)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Yield {
    /// Stays with the holder.
    Never,
    /// Yields if the path has no uncommitted changes.
    IfClean,
    /// Yields without looking at the working tree (directory leases and
    /// files outside any checkout).
    Now,
}

/// Why a lease does or does not give way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// The holder ended with the file dirty.
    Orphaned,
    /// The holder session has ended.
    HolderEnded,
    /// The holder has a call in progress.
    Busy,
    /// An implicit file lease: it follows the file's uncommitted changes.
    Implicit,
    /// A waited-for lease inside its grace period.
    Grace,
    /// A waited-for file lease past its grace period: it follows the file.
    GraceOver,
    /// Not used for longer than the idle limit.
    Expired,
    /// Committed by the holder, whose turn has since ended.
    Committed,
    /// An explicit lease in use.
    Held,
}

impl Why {
    pub fn as_str(self) -> &'static str {
        match self {
            Why::Orphaned => "orphaned",
            Why::HolderEnded => "holder_ended",
            Why::Busy => "busy",
            Why::Implicit => "implicit",
            Why::Grace => "grace",
            Why::GraceOver => "grace_over",
            Why::Expired => "expired",
            Why::Committed => "committed",
            Why::Held => "held",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Verdict {
    pub yields: Yield,
    pub why: Why,
    /// When a hold that depends only on time ends, so waits can be
    /// re-evaluated then.
    pub until: Option<i64>,
}

fn active_verdict(l: &LeaseFacts, h: &HolderFacts, now: i64, lim: &Limits, free: Yield) -> Verdict {
    let v = |yields, why, until| Verdict { yields, why, until };

    // Implicit file leases in a checkout follow the file's uncommitted changes.
    if l.in_repo && !l.is_prefix && l.source.is_implicit() {
        return v(Yield::IfClean, Why::Implicit, None);
    }

    // Waited-for file leases are kept for a grace period after the grant. A
    // waited-for directory, or a file outside a checkout, is explicit
    // (leases.md sections 4 and 7).
    if l.source == Source::Wait && l.in_repo && !l.is_prefix {
        let until = l.acquired_at.saturating_add(lim.waited_grace_ms);
        if now < until {
            return v(Yield::Never, Why::Grace, Some(until));
        }
        return v(Yield::IfClean, Why::GraceOver, None);
    }

    // Explicit leases, every directory lease, and files outside a checkout.
    let idle_until = l.touched_at.saturating_add(lim.explicit_idle_ms);
    if now >= idle_until {
        return v(free, Why::Expired, None);
    }
    if l.committed_at.is_some() && h.state.is_idle() {
        return v(free, Why::Committed, None);
    }
    v(Yield::Never, Why::Held, Some(idle_until))
}

/// Whether a lease held by someone else gives way to a new request at `now`
/// (leases.md section 5 step 4).
pub fn verdict(l: &LeaseFacts, h: &HolderFacts, now: i64, lim: &Limits) -> Verdict {
    let free = if l.is_prefix || !l.in_repo { Yield::Now } else { Yield::IfClean };
    let v = |yields, why, until| Verdict { yields, why, until };

    if l.state == LeaseState::Orphaned {
        return v(free, Why::Orphaned, None);
    }
    if h.state.is_ended() {
        let Some(handoff_until) = h.state.clear_handoff_until(h.ended_at, now, lim.clear_handoff_ms) else {
            return v(free, Why::HolderEnded, None);
        };
        // Active lease preserved during the `/clear` handoff grace window
        // awaiting same-process `take_over`. Non-yielding leases remain held
        // until the earlier of their normal expiry or the handoff deadline.
        return match active_verdict(l, h, now, lim, free) {
            Verdict { yields: Yield::Never, why, until } => {
                let bound = until.map_or(handoff_until, |u| u.min(handoff_until));
                v(Yield::Never, why, Some(bound))
            }
            other => other,
        };
    }
    if h.busy {
        return v(Yield::Never, Why::Busy, None);
    }

    active_verdict(l, h, now, lim, free)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIM: Limits = Limits {
        explicit_idle_ms: 1_800_000,
        waited_grace_ms: 600_000,
        clear_handoff_ms: CLEAR_HANDOFF_MS,
    };

    fn lease(source: Source) -> LeaseFacts {
        LeaseFacts {
            is_prefix: false,
            in_repo: true,
            state: LeaseState::Active,
            source,
            acquired_at: 0,
            touched_at: 0,
            committed_at: None,
        }
    }

    const LIVE: HolderFacts = HolderFacts { state: SessionState::Active, ended_at: None, busy: false };
    const IDLE: HolderFacts = HolderFacts { state: SessionState::Idle, ended_at: None, busy: false };

    fn y(l: &LeaseFacts, h: &HolderFacts, now: i64) -> Yield {
        verdict(l, h, now, &LIM).yields
    }

    #[test]
    fn session_state_serialization_and_parsing_round_trip() {
        for (st, txt) in [
            (SessionState::Active, "active"),
            (SessionState::Idle, "idle"),
            (SessionState::Ended, "ended"),
        ] {
            assert_eq!(st.as_str(), txt);
            assert_eq!(SessionState::parse(txt), Some(st));
            let json = serde_json::to_string(&st).unwrap();
            assert_eq!(json, format!("\"{txt}\""));
            assert_eq!(serde_json::from_str::<SessionState>(&json).unwrap(), st);
        }
        assert_eq!(SessionState::parse("unknown"), None);
        assert!(SessionState::Active.is_live() && !SessionState::Active.is_ended() && !SessionState::Active.is_idle());
        assert!(SessionState::Idle.is_live() && !SessionState::Idle.is_ended() && SessionState::Idle.is_idle());
        assert!(!SessionState::Ended.is_live() && SessionState::Ended.is_ended() && !SessionState::Ended.is_idle());
    }

    #[test]
    fn clear_handoff_window_boundaries() {
        let ended = SessionState::Ended;
        // Inside 60s window.
        assert_eq!(ended.clear_handoff_until(Some(1_000), 1_000, CLEAR_HANDOFF_MS), Some(61_000));
        assert!(ended.in_clear_handoff(Some(1_000), 60_999, CLEAR_HANDOFF_MS));
        assert!(!ended.clear_handoff_expired(Some(1_000), 60_999, CLEAR_HANDOFF_MS));

        // Exactly at and past boundary.
        assert_eq!(ended.clear_handoff_until(Some(1_000), 61_000, CLEAR_HANDOFF_MS), None);
        assert!(!ended.in_clear_handoff(Some(1_000), 61_000, CLEAR_HANDOFF_MS));
        assert!(ended.clear_handoff_expired(Some(1_000), 61_000, CLEAR_HANDOFF_MS));

        // Missing ended_at or non-positive handoff window is immediately expired for Ended.
        assert!(!ended.in_clear_handoff(None, 1_000, CLEAR_HANDOFF_MS));
        assert!(ended.clear_handoff_expired(None, 1_000, CLEAR_HANDOFF_MS));
        assert!(ended.clear_handoff_expired(Some(1_000), 1_000, 0));

        // Live sessions are neither in handoff nor handoff-expired.
        for live in [SessionState::Active, SessionState::Idle] {
            assert!(!live.in_clear_handoff(Some(1_000), 1_000, CLEAR_HANDOFF_MS));
            assert!(!live.clear_handoff_expired(Some(1_000), 100_000, CLEAR_HANDOFF_MS));
        }
    }

    #[test]
    fn clear_handoff_protects_clean_active_leases_until_window_elapses() {
        let clearing = HolderFacts { state: SessionState::Ended, ended_at: Some(1_000), busy: false };
        let explicit = lease(Source::Cli);
        let dir = LeaseFacts { is_prefix: true, ..explicit };
        let orphan = LeaseFacts { state: LeaseState::Orphaned, ..explicit };
        let implicit = lease(Source::Edit);

        // Within handoff window (now = 2_000 < 61_000): explicit & dir stay held with until = 61_000.
        let ve = verdict(&explicit, &clearing, 2_000, &LIM);
        assert_eq!((ve.yields, ve.why, ve.until), (Yield::Never, Why::Held, Some(61_000)));
        let vd = verdict(&dir, &clearing, 2_000, &LIM);
        assert_eq!((vd.yields, vd.why, vd.until), (Yield::Never, Why::Held, Some(61_000)));
        // Orphaned leases still report Why::Orphaned, and clean implicit still yields as Implicit.
        assert_eq!(verdict(&orphan, &clearing, 2_000, &LIM).why, Why::Orphaned);
        assert_eq!(verdict(&implicit, &clearing, 2_000, &LIM).why, Why::Implicit);

        // If normal idle limit ends before handoff deadline, until takes the earlier bound.
        let expiring_soon = LeaseFacts { touched_at: 0, ..explicit };
        let short_lim = Limits { explicit_idle_ms: 10_000, waited_grace_ms: 5_000, clear_handoff_ms: 60_000 };
        let vs = verdict(&expiring_soon, &clearing, 2_000, &short_lim);
        assert_eq!((vs.yields, vs.why, vs.until), (Yield::Never, Why::Held, Some(10_000)));

        // Once handoff window expires (now = 61_000): active leases yield as HolderEnded.
        let ve_after = verdict(&explicit, &clearing, 61_000, &LIM);
        assert_eq!((ve_after.yields, ve_after.why, ve_after.until), (Yield::IfClean, Why::HolderEnded, None));
        let vd_after = verdict(&dir, &clearing, 61_000, &LIM);
        assert_eq!((vd_after.yields, vd_after.why, vd_after.until), (Yield::Now, Why::HolderEnded, None));
    }

    #[test]
    fn derived_stalled_single_source_predicate() {
        let base = StalledFacts {
            lease_state: LeaseState::Active,
            is_prefix: false,
            in_repo: true,
            dirty: true,
            holder_state: SessionState::Active,
            holder_last_seen_at: 1_000,
            holder_has_call: false,
            holder_waiting: false,
        };
        let threshold = 10_000;
        // Boundary: must be strictly greater than threshold.
        assert!(!is_stalled(&base, 11_000, threshold));
        assert!(is_stalled(&base, 11_001, threshold));
        assert_eq!(stalled_since(1_000, 15_000, threshold), 11_000);

        // Clean, dir, non-repo, orphaned, ended, active call, or waiting are never stalled.
        assert!(!is_stalled(&StalledFacts { dirty: false, ..base }, 20_000, threshold));
        assert!(may_be_stalled(&StalledFacts { dirty: false, ..base }, 20_000, threshold));
        assert!(!is_stalled(&StalledFacts { is_prefix: true, ..base }, 20_000, threshold));
        assert!(!is_stalled(&StalledFacts { in_repo: false, ..base }, 20_000, threshold));
        assert!(!is_stalled(&StalledFacts { lease_state: LeaseState::Orphaned, ..base }, 20_000, threshold));
        assert!(!is_stalled(&StalledFacts { holder_state: SessionState::Ended, ..base }, 20_000, threshold));
        assert!(!is_stalled(&StalledFacts { holder_has_call: true, ..base }, 20_000, threshold));
        assert!(!is_stalled(&StalledFacts { holder_waiting: true, ..base }, 20_000, threshold));
        // Idle live session with dirty file past threshold IS stalled.
        assert!(is_stalled(&StalledFacts { holder_state: SessionState::Idle, ..base }, 20_000, threshold));
    }

    #[test]
    fn implicit_yields_if_clean_unless_busy() {
        assert_eq!(y(&lease(Source::Edit), &LIVE, 1), Yield::IfClean);
        let busy = HolderFacts { busy: true, ..LIVE };
        assert_eq!(y(&lease(Source::Edit), &busy, 1), Yield::Never);
    }

    #[test]
    fn explicit_kept_until_idle_limit() {
        let l = lease(Source::Cli);
        let v = verdict(&l, &LIVE, 1000, &LIM);
        assert_eq!((v.yields, v.why, v.until), (Yield::Never, Why::Held, Some(1_800_000)));
        let v = verdict(&l, &LIVE, 1_800_000, &LIM);
        assert_eq!((v.yields, v.why), (Yield::IfClean, Why::Expired));
    }

    #[test]
    fn committed_explicit_yields_once_turn_ended() {
        let l = LeaseFacts { committed_at: Some(5), ..lease(Source::Cli) };
        assert_eq!(y(&l, &LIVE, 10), Yield::Never);
        let v = verdict(&l, &IDLE, 10, &LIM);
        assert_eq!((v.yields, v.why), (Yield::IfClean, Why::Committed));
        let d = LeaseFacts { is_prefix: true, ..l };
        assert_eq!(y(&d, &IDLE, 10), Yield::Now);
        let busy = HolderFacts { busy: true, ..IDLE };
        assert_eq!(y(&l, &busy, 10), Yield::Never);
    }

    #[test]
    fn uncommitted_explicit_kept_when_idle() {
        let l = lease(Source::Cli);
        assert_eq!(y(&l, &IDLE, 10), Yield::Never);
    }

    #[test]
    fn waited_grace_period() {
        let l = lease(Source::Wait);
        let v = verdict(&l, &IDLE, 100, &LIM);
        assert_eq!((v.yields, v.why, v.until), (Yield::Never, Why::Grace, Some(600_000)));
        assert_eq!(y(&l, &LIVE, 600_000), Yield::IfClean);
        let d = LeaseFacts { is_prefix: true, ..l };
        let v = verdict(&d, &LIVE, 600_000, &LIM);
        assert_eq!((v.yields, v.until), (Yield::Never, Some(1_800_000)));
    }

    #[test]
    fn orphaned_and_ended() {
        let l = LeaseFacts { state: LeaseState::Orphaned, ..lease(Source::Cli) };
        assert_eq!(y(&l, &LIVE, 1), Yield::IfClean);
        let gone = HolderFacts { state: SessionState::Ended, ended_at: None, busy: false };
        assert_eq!(y(&lease(Source::Cli), &gone, 1), Yield::IfClean);
        let d = LeaseFacts { is_prefix: true, ..lease(Source::Cli) };
        assert_eq!(y(&d, &gone, 1), Yield::Now);
    }

    #[test]
    fn outside_checkout_follows_explicit_rule() {
        let l = LeaseFacts { in_repo: false, ..lease(Source::Edit) };
        assert_eq!(y(&l, &LIVE, 1), Yield::Never);
        assert_eq!(y(&l, &LIVE, 1_800_000), Yield::Now);
    }

    #[test]
    fn covering() {
        assert!(covers("src", true, "src/a.ts", false));
        assert!(covers("src", true, "src/auth", true));
        assert!(!covers("src/a.ts", false, "src", true));
        assert!(covers("a.txt", false, "a.txt", false));
        assert!(!covers("src/auth", true, "src", true));
    }

    #[test]
    fn waited_directory_is_explicit() {
        // No grace period: a waited-for directory follows the explicit rules
        // (leases.md section 7), so it yields once committed under and idle.
        let d = LeaseFacts { is_prefix: true, committed_at: Some(1), ..lease(Source::Wait) };
        assert_eq!(verdict(&d, &IDLE, 2, &LIM).why, Why::Committed);
        assert_eq!(y(&d, &LIVE, 2), Yield::Never);
        assert_eq!(y(&d, &LIVE, 1_800_000), Yield::Now);
        let out = LeaseFacts { in_repo: false, ..lease(Source::Wait) };
        assert_eq!(verdict(&out, &LIVE, 2, &LIM).why, Why::Held);
        let f = lease(Source::Wait);
        assert_eq!(verdict(&f, &IDLE, 2, &LIM).why, Why::Grace);
    }
}
