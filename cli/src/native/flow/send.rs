//! Deciding which tier sends a request next, and the writes already sent.

use async_trait::async_trait;

use super::*;

pub(crate) fn is_accepted(status: Option<u16>) -> bool {
    matches!(status, Some(200..=399))
}

/// The writes a run has sent, by any tier. A write goes out once per run.
#[derive(Default)]
pub struct WriteLedger {
    sent: std::collections::HashSet<String>,
    replayed: bool,
}

impl WriteLedger {
    /// Note a write's answer: an accepted answer or an unknown outcome (which
    /// includes a 5xx or 408) means it may have been applied; a 4xx rejection
    /// does not.
    pub fn record(&mut self, req: &PreparedRequest, result: &TierResult) {
        if req.write && (is_accepted(result.status) || result.stop == Some(Stop::OutcomeUnknown)) {
            self.sent.insert(req.id.clone());
        }
    }

    /// The replay repeated every recorded command, writes included.
    pub fn replay_ran(&mut self, flow: &Flow) {
        self.replayed = true;
        self.sent.extend(flow.writes.iter().map(|w| w.id.clone()));
    }

    pub fn already_sent(&self, id: &str) -> bool {
        self.sent.contains(id)
    }

    /// A write the replay would repeat that this run already sent.
    pub fn first_repeated_by_replay(&self, flow: &Flow) -> Option<String> {
        flow.writes
            .iter()
            .find(|w| self.sent.contains(&w.id))
            .map(|w| w.id.clone())
    }
}

/// The tier to try next for a request, given the attempts made so far, or
/// `None` when the request is settled. A write that was already sent is only
/// answered from the replay's capture, never sent again.
pub fn next_tier(
    flow: &Flow,
    req: &PreparedRequest,
    attempts: &[TierResult],
    ledger: &WriteLedger,
) -> Option<Tier> {
    next_tier_from(req, start_tier(flow, &req.id), attempts, ledger)
}

/// Like `next_tier`, from a start tier a run picked instead of the file's.
fn next_tier_from(
    req: &PreparedRequest,
    start: Option<Tier>,
    attempts: &[TierResult],
    ledger: &WriteLedger,
) -> Option<Tier> {
    if req.write && ledger.already_sent(&req.id) {
        return (attempts.is_empty() && ledger.replayed).then_some(Tier::Replay);
    }
    let order = tiers_from(start);
    let Some(last) = attempts.last() else {
        return order.first().copied();
    };
    // The site answered with something every tier would get again, or the
    // request worked, or a write was accepted.
    if last.ok || last.stop.is_some() || (req.write && is_accepted(last.status)) {
        return None;
    }
    // A rejected input fails the same way on every tier, except a write the
    // site did not accept: its tokens may be stale and the page can send it once.
    // A read also goes on after a transport error, and after a 5xx once an
    // earlier tier saw the site change.
    if !last.drift && !last.skipped && !req.write {
        let server_error = matches!(last.status, Some(500..=599));
        let saw_drift = attempts.iter().any(|a| a.drift);
        if !(last.transport || (server_error && saw_drift)) {
            return None;
        }
    }
    let at = order.iter().position(|t| *t == last.tier)?;
    order.get(at + 1).copied()
}

/// Whether a request starts at the replay tier.
pub fn starts_at_replay(flow: &Flow, id: &str) -> bool {
    tiers_for(flow, id).first() == Some(&Tier::Replay)
}

/// The tier a request starts on as the flow file records it.
fn start_tier(flow: &Flow, id: &str) -> Option<Tier> {
    flow.request(id).and_then(|r| r.tier)
}

/// Tiers to try for a request, starting from the one that last worked.
pub(crate) fn tiers_for(flow: &Flow, id: &str) -> Vec<Tier> {
    tiers_from(start_tier(flow, id))
}

/// Tiers to try, from `start` on; absent or unknown starts with HTTP.
fn tiers_from(start: Option<Tier>) -> Vec<Tier> {
    let at = start
        .and_then(|t| Tier::ALL.iter().position(|x| *x == t))
        .unwrap_or(0);
    Tier::ALL[at..].to_vec()
}

/// What a sender may look at besides the request.
pub struct SendCtx<'a> {
    pub ledger: &'a WriteLedger,
    /// Requests from this one on that may fall back to the replay.
    pub wanted: &'a [&'a PreparedRequest],
}

/// The senders of a run, one per tier, sharing whatever they borrow.
#[allow(clippy::double_must_use)]
#[async_trait]
pub trait Senders: Send {
    async fn send(&mut self, tier: Tier, req: &PreparedRequest, ctx: &SendCtx<'_>) -> TierResult;
    /// Whether the recorded commands have run in this run.
    fn replay_ran(&self) -> bool;
}

/// What the tiers need from the browser session: its cookies and routes,
/// the active tab, and the commands a replay runs.
#[allow(clippy::double_must_use)]
#[async_trait]
pub trait Browser: Send {
    async fn cookie_header(&mut self, url: &str) -> Option<String>;
    async fn routed_response(&mut self, url: &str) -> Option<RoutedResponse>;
    async fn tab_url(&mut self) -> Option<String>;
    async fn eval(&mut self, script: &str) -> Result<Value, String>;
    async fn ensure_browser(&mut self) -> Result<(), String>;
    /// Start collecting requests; the mark says where this replay's begin.
    async fn begin_capture(&mut self) -> Result<usize, String>;
    async fn run(&mut self, cmd: &Value) -> Value;
    /// Requests sent since `mark`, after letting pending responses land.
    async fn captured_since(&mut self, mark: usize) -> Vec<HarEntry>;
    async fn end_capture(&mut self);
    /// Whether a write only the replay sends may go out.
    fn write_approved(&self, write: &Write) -> Result<(), String>;
    /// The protocol of the session the replay runs in, when one is attached.
    fn protocol(&self) -> Option<crate::native::command_spec::Protocol>;
}

/// Send each request through its tiers. `check` runs on every request after
/// its references are filled and may refuse the run.
pub async fn run_requests(
    flow: &Flow,
    requests: &[PreparedRequest],
    senders: &mut dyn Senders,
    check: &(dyn Fn(&PreparedRequest) -> Result<(), String> + Sync),
) -> Result<Vec<TierResult>, String> {
    let mut results = Vec::new();
    let mut bodies: HashMap<String, Value> = HashMap::new();
    let mut ledger = WriteLedger::default();
    // A request pinned to the replay repeats every recorded command, so nothing
    // before it goes out over HTTP first: that write would land twice, and the
    // replay refuses to repeat a write the ledger already has.
    let pinned = requests
        .iter()
        .position(|r| start_tier(flow, &r.id) == Some(Tier::Replay));
    for (index, prepared) in requests.iter().enumerate() {
        let req = &match prepared.resolve(&bodies) {
            Ok(r) => r,
            Err(e) => {
                results.push(TierResult::fail(
                    prepared,
                    Tier::Http,
                    Instant::now(),
                    Failure::drift(e),
                ));
                break;
            }
        };
        check(req)?;
        // Later requests are filled with what is known so far, so the replay
        // can find their captured answers.
        let filled: Vec<PreparedRequest> = requests[index..]
            .iter()
            .enumerate()
            .filter(|(offset, r)| {
                r.id == req.id
                    || r.write
                    || pinned.is_some_and(|at| index + *offset < at)
                    || starts_at_replay(flow, &r.id)
            })
            .map(|(_, r)| match r.id == req.id {
                true => req.clone(),
                false => r.resolve(&bodies).unwrap_or_else(|_| r.clone()),
            })
            .collect();
        let wanted: Vec<&PreparedRequest> = filled.iter().collect();
        let first_attempt = results.len();
        let mut done = false;
        let start = match pinned {
            Some(at) if index < at => Some(Tier::Replay),
            _ => start_tier(flow, &req.id),
        };
        while let Some(tier) = next_tier_from(req, start, &results[first_attempt..], &ledger) {
            let result = {
                let ctx = SendCtx {
                    ledger: &ledger,
                    wanted: &wanted,
                };
                senders.send(tier, req, &ctx).await
            };
            if tier == Tier::Replay && senders.replay_ran() {
                ledger.replay_ran(flow);
            }
            if let Some(body) = result.body.as_ref().filter(|_| result.ok) {
                bodies.insert(req.id.clone(), body.clone());
            }
            ledger.record(req, &result);
            done = result.ok;
            results.push(result);
        }
        if !done {
            break;
        }
    }
    Ok(results)
}
