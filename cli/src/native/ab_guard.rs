#![allow(dead_code)]
//! Isolated-world `ab_guard` input shield that cancels trusted key and mouse events
//! inside frames whose origin denies input actions.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use serde_json::{json, Value};

use super::actions::DaemonState;
use super::bidi::session::BidiSession;
use super::cdp::client::CdpClient;
use super::origin_policy::{collect_frame_tree, effective_frame_origin, FrameNode};
use super::policy::{rule_matches_action, ActionPolicy, PolicyResult};

pub(crate) const AB_GUARD_WORLD: &str = "ab_guard";
const INPUT_ACTIONS: &[&str] = &["fill", "type", "press", "click"];
const KEY_MASK: u64 = 0b0111;
const MOUSE_MASK: u64 = 0b1000;
const ADD_PRELOAD: &str = "Page.addScriptToEvaluateOnNewDocument";
const REMOVE_PRELOAD: &str = "Page.removeScriptToEvaluateOnNewDocument";

const GUARD_INSTALL_JS: &str = r#"function (key, mouse) {
  const cur = globalThis.__abGuard;
  if (!key && !mouse) { if (cur && Array.isArray(cur.listeners)) for (const l of cur.listeners) window.removeEventListener(l.type, l.handler, true); delete globalThis.__abGuard; return; }
  if (cur && Array.isArray(cur.listeners)) { cur.key = key; cur.mouse = mouse; return; }
  const state = { key, mouse, listeners: [] }, block = (e, k) => { if (!e.isTrusted) return; const c = globalThis.__abGuard; if (c && (k ? c.key : c.mouse)) { e.stopImmediatePropagation(); e.preventDefault(); } }, attach = (t, k) => { const h = (e) => block(e, k); window.addEventListener(t, h, { capture: true, passive: false }); state.listeners.push({ type: t, handler: h }); }; globalThis.__abGuard = state;
  for (const t of ["keydown","keypress","keyup","beforeinput","input","textInput","paste"]) attach(t, true); for (const t of ["click","mousedown","mouseup","dblclick","contextmenu","auxclick","pointerdown","pointerup","wheel","mousemove","pointermove","touchstart","touchmove","touchend","touchcancel"]) attach(t, false);
}"#;

const ORIGIN_GUARD_EVAL_JS: &str = r#"  const DP = { http: 80, ws: 80, https: 443, wss: 443, ftp: 21 }, dp = (s) => DP[s] || null;
  const parseOrigin = (o) => { if (!o || o.toLowerCase() === "null" || /\s/.test(o)) return undefined; if (o.toLowerCase() === "file://") return null; try { const u = new URL(o), sc = u.protocol.slice(0, -1), po = u.port ? Number(u.port) : null; return sc === "file" || u.hostname.includes("*") ? undefined : { scheme: sc, host: u.hostname, port: dp(sc) === po ? null : po }; } catch { return undefined; } };
  const resolveOrigin = () => { let o = "", h = ""; try { o = window.origin || ""; } catch {} try { h = location.href || ""; } catch {}
    if ((!o || o === "null") && (h === "about:blank" || h === "about:srcdoc")) for (let p = window.parent, d = 0; d < 32 && p && p !== window; d += 1) { try { if (p.origin && p.origin !== "null") { o = p.origin; break; } if (p === p.parent) break; p = p.parent; } catch { break; } }
    if (!o || o === "null") { if (/^file:/i.test(h)) o = "file://"; else try { o = new URL(h).origin || ""; } catch {} }
    return o === "null" ? "" : o; };
  const matches = (p, s) => {
    if (p === undefined) return false; if (s.any) return true; if (s.file) return p === null;
    if (!p || p.scheme === "file" || (s.scheme && p.scheme !== s.scheme)) return false;
    if ((s.hostExact && p.host !== s.hostExact) || (s.hostSuffix && !(p.host === s.hostSuffix || p.host.endsWith("." + s.hostSuffix)))) return false;
    return s.scheme ? (s.portAny || (s.portDefault ? p.port === null : p.port === (dp(s.scheme) === s.portExact ? null : s.portExact))) : (s.portAny || s.portDefault || s.portExact == null || p.port === s.portExact || (p.port === null && dp(p.scheme) === s.portExact));
  };
  const parsed = parseOrigin(resolveOrigin()), rules = config.rules.filter((r) => matches(parsed, r.pattern)), all = config.keyMask | config.mouseMask;
  let denied = config.failClosed ? all : config.globalDeny;
  if (!config.failClosed) { for (const r of rules) denied |= r.deny; if (config.defaultDeny) { let k = config.globalAllow | config.globalConfirm; for (const r of rules) k |= r.allow | r.confirm; denied |= all & ~k; } else for (const r of rules) if (r.hasAllow) denied |= all & ~r.allow; }
  install((denied & config.keyMask) === config.keyMask, (denied & config.mouseMask) === config.mouseMask);"#;
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct GuardScope {
    pub(crate) key: bool,
    pub(crate) mouse: bool,
}
impl GuardScope {
    pub(crate) fn active(self) -> bool {
        self.key || self.mouse
    }
}
#[derive(Debug, Default)]
pub(crate) struct AbGuardTracker {
    pub(crate) sig: Option<String>,
    pub(crate) preloads: HashMap<String, (String, String)>,
    pub(crate) frames: HashMap<String, (String, String, GuardScope)>,
    pub(crate) bidi_preload: Option<(String, String)>,
    pub(crate) bidi_contexts: HashMap<String, GuardScope>,
}
impl AbGuardTracker {
    fn preload_matches(&self, decl: &str) -> bool {
        self.bidi_preload.as_ref().map(|(_, s)| s.as_str()) == Some(decl)
    }
    async fn sync_preload(&mut self, client: &CdpClient, sid: &str, src: &str) -> bool {
        let entry = self.preloads.get(sid);
        if entry.is_some_and(|(_, s)| s == src) {
            return true;
        }
        if let Some((old, _)) = entry.cloned() {
            if !remove_preload(client, sid, &old).await {
                return false;
            }
            self.preloads.remove(sid);
        }
        let params = json!({ "source": src, "worldName": AB_GUARD_WORLD });
        let Ok(r) = cdp_send(client, ADD_PRELOAD, params, sid).await else {
            return false;
        };
        let Some(id) = r["identifier"].as_str() else {
            return false;
        };
        self.preloads.insert(sid.into(), (id.into(), src.into()));
        true
    }
    async fn sync_frame(&mut self, c: &CdpClient, n: &FrameNode, sc: GuardScope, fc: bool) -> bool {
        let s = &n.session_id;
        let f = &n.frame_id;
        let doc = n.loader_id.as_deref().unwrap_or_default();
        let prior = self.frames.get(f);
        let same = prior.is_some_and(|(a, d, m)| a == s && d == doc && *m == sc);
        if !sc.active() {
            let ok = (!fc && !self.frames.contains_key(f)) || clear_frame(c, s, f).await;
            if ok {
                self.frames.remove(f);
            } else if fc {
                self.frames.insert(f.clone(), (s.clone(), doc.into(), sc));
            }
            return ok;
        }
        if same || cdp_apply(c, s, f, sc).await.is_ok() {
            if !same {
                self.frames.insert(f.clone(), (s.clone(), doc.into(), sc));
            }
            return true;
        }
        false
    }
    async fn remove_bidi_preload(&mut self, ff: &BidiSession) -> bool {
        let Some((old, _)) = self.bidi_preload.clone() else {
            return true;
        };
        let params = json!({ "script": old });
        let sent = ff.bidi.send("script.removePreloadScript", params).await;
        if sent.is_err() {
            return false;
        }
        self.bidi_preload = None;
        true
    }
    async fn disarm_bidi(&mut self, ff: &BidiSession, contexts: &[BidiContext]) -> bool {
        let mut ok = self.remove_bidi_preload(ff).await;
        let tracked: Vec<String> = self.bidi_contexts.keys().cloned().collect();
        for ctx in &tracked {
            let cleared = bidi_apply(ff, ctx, GuardScope::default()).await.is_ok();
            if cleared {
                self.bidi_contexts.remove(ctx);
            }
            ok &= cleared;
        }
        for (ctx, _, _) in contexts.iter().filter(|(c, _, _)| !tracked.contains(c)) {
            ok &= bidi_apply(ff, ctx, GuardScope::default()).await.is_ok();
        }
        ok
    }
}
fn action_mask(list: Option<&[String]>) -> u64 {
    let mut mask = 0;
    for (i, a) in INPUT_ACTIONS.iter().enumerate() {
        mask |= u64::from(rule_matches_action(list, a)) << i;
    }
    mask
}
fn is_deny(p: &ActionPolicy, action: &str, origin: Option<&str>) -> bool {
    matches!(p.check_for_origin(action, origin), PolicyResult::Deny(_))
}
pub(crate) fn guard_scope_for_origin(policy: &ActionPolicy, origin: Option<&str>) -> GuardScope {
    let denied = |actions: &[&str]| actions.iter().all(|a| is_deny(policy, a, origin));
    let key = denied(&INPUT_ACTIONS[..3]);
    let mouse = denied(&INPUT_ACTIONS[3..]);
    GuardScope { key, mouse }
}
pub(crate) fn policy_needs_guard(policy: &ActionPolicy) -> bool {
    let denies = |a: &&str| matches!(policy.check(a), PolicyResult::Deny(_));
    let rules = policy.origin_rules();
    policy.has_load_error()
        || policy.is_default_deny()
        || INPUT_ACTIONS.iter().any(denies)
        || rules.iter().any(|(_, r)| {
            let hit = |a: &&str| rule_matches_action(r.deny.as_deref(), a);
            r.allow.as_ref().is_some_and(|a| !a.is_empty()) || INPUT_ACTIONS.iter().any(hit)
        })
}
pub(crate) fn policy_signature(policy: Option<&ActionPolicy>) -> Option<String> {
    serde_json::to_string(&compile_config(policy?)).ok()
}
fn compile_config(policy: &ActionPolicy) -> Value {
    let mut rules = Vec::new();
    for (pat, r) in policy.origin_rules() {
        rules.push(json!({ "pattern": pat.to_spec(), "deny": action_mask(r.deny.as_deref()), "allow": action_mask(r.allow.as_deref()), "hasAllow": r.allow.as_ref().is_some_and(|a| !a.is_empty()), "confirm": action_mask(r.confirm.as_deref()) }));
    }
    json!({ "keyMask": KEY_MASK, "mouseMask": MOUSE_MASK, "failClosed": policy.has_load_error(), "defaultDeny": policy.is_default_deny(), "globalDeny": action_mask(policy.deny.as_deref()), "globalAllow": action_mask(policy.allow.as_deref()), "globalConfirm": action_mask(policy.confirm.as_deref()), "rules": rules })
}
fn preload_body(policy: &ActionPolicy) -> String {
    let cfg = serde_json::to_string(&compile_config(policy)).unwrap_or_else(|_| "{}".into());
    let head = format!("  const config = {cfg};\n  const install = {GUARD_INSTALL_JS};\n");
    format!("{head}{ORIGIN_GUARD_EVAL_JS}")
}
pub(crate) fn cdp_preload_script(policy: &ActionPolicy) -> String {
    format!("(() => {{\n{}\n}})();", preload_body(policy))
}
pub(crate) fn bidi_preload_fn(policy: &ActionPolicy) -> String {
    format!("() => {{\n{}\n}}", preload_body(policy))
}
pub(crate) fn apply_scope_script(scope: GuardScope) -> String {
    format!("({GUARD_INSTALL_JS})({}, {});", scope.key, scope.mouse)
}
pub(crate) fn policy_changed(state: &DaemonState) -> bool {
    policy_signature(state.policy.as_ref()) != state.ab_guard.sig
}
pub(crate) fn clear(state: &mut DaemonState) {
    state.ab_guard = AbGuardTracker::default();
}
pub(crate) fn forget_frame(state: &mut DaemonState, frame_id: &str) {
    state.ab_guard.frames.remove(frame_id);
}
pub(crate) fn forget_session(state: &mut DaemonState, session_id: &str) {
    state.ab_guard.preloads.remove(session_id);
    let frames = &mut state.ab_guard.frames;
    frames.retain(|_, (sid, _, _)| sid != session_id);
}
/// Forget tracked frames so the next sync re-arms after the document is replaced.
pub(crate) fn invalidate_frames(state: &mut DaemonState) {
    state.ab_guard.frames.clear();
    state.ab_guard.bidi_contexts.clear();
}
pub(crate) async fn prepare_new_session(state: &mut DaemonState, session_id: &str) {
    let Some(policy) = state.policy.clone().filter(policy_needs_guard) else {
        return;
    };
    let Some(client) = state.browser.as_ref().map(|m| m.client.clone()) else {
        return;
    };
    let source = cdp_preload_script(&policy);
    let tracker = &mut state.ab_guard;
    tracker.sync_preload(&client, session_id, &source).await;
}
async fn cdp_send(c: &CdpClient, method: &str, params: Value, sid: &str) -> Result<Value, String> {
    c.send_command(method, Some(params), Some(sid)).await
}
async fn remove_preload(client: &CdpClient, sid: &str, id: &str) -> bool {
    let params = json!({ "identifier": id });
    cdp_send(client, REMOVE_PRELOAD, params, sid).await.is_ok()
}
async fn cdp_apply(c: &CdpClient, s: &str, f: &str, sc: GuardScope) -> Result<(), String> {
    let p = json!({ "frameId": f, "worldName": AB_GUARD_WORLD });
    let world = cdp_send(c, "Page.createIsolatedWorld", p, s).await?;
    let cid = world["executionContextId"]
        .as_i64()
        .ok_or("no executionContextId")?;
    let expr = apply_scope_script(sc);
    let p = json!({ "contextId": cid, "expression": expr, "returnByValue": true });
    let eval = cdp_send(c, "Runtime.evaluate", p, s).await?;
    if eval.get("exceptionDetails").is_some() {
        return Err("guard apply threw".into());
    }
    Ok(())
}
async fn clear_frame(c: &CdpClient, s: &str, f: &str) -> bool {
    cdp_apply(c, s, f, GuardScope::default()).await.is_ok()
}
/// Seeds pre-existing attached iframe sessions through bounded daemon setup.
async fn seed_attached_iframes(state: &mut DaemonState) {
    let Some(client) = state.browser.as_ref().map(|m| m.client.clone()) else {
        return;
    };
    for (fid, sid) in client.attached_iframe_sessions() {
        if state.iframe_sessions.get(&fid) == Some(&sid) {
            continue;
        }
        let _ = state.setup_attached_iframe_session(&fid, &sid, false).await;
    }
}
pub(crate) async fn sync(state: &mut DaemonState) {
    let done = if state.bidi.is_some() {
        tokio::time::timeout(SYNC_DEADLINE, sync_bidi(state)).await
    } else {
        tokio::time::timeout(SYNC_DEADLINE, sync_cdp(state)).await
    };
    if done.is_err() {
        state.ab_guard.sig = None;
    }
}
async fn sync_cdp(state: &mut DaemonState) {
    let policy = state.policy.clone();
    let needs = policy.as_ref().is_some_and(policy_needs_guard);
    if needs && state.browser.as_ref().is_some_and(|m| m.is_attached()) {
        Box::pin(seed_attached_iframes(state)).await;
    }
    let next_sig = policy_signature(policy.as_ref());
    let replaced = state.ab_guard.sig.is_some() && state.ab_guard.sig != next_sig;
    let Some(client) = state.browser.as_ref().map(|m| m.client.clone()) else {
        return;
    };
    let browser = state.browser.as_ref();
    let mut sessions = browser.map(|m| m.page_session_ids()).unwrap_or_default();
    if sessions.is_empty() {
        let active = browser.and_then(|m| m.active_session_id().ok());
        sessions.extend(active.map(str::to_string));
    }
    if sessions.is_empty() {
        return;
    }
    if !needs && state.ab_guard.frames.is_empty() && state.ab_guard.preloads.is_empty() {
        state.ab_guard.sig = next_sig;
        return;
    }
    let mut live = Vec::new();
    let mut live_ids = HashSet::new();
    for sid in &sessions {
        let tree = collect_frame_tree(&client, sid, &state.iframe_sessions).await;
        let nodes = tree.frames();
        let fresh = nodes.filter(|n| live_ids.insert(n.frame_id.clone()));
        live.extend(fresh.cloned());
    }
    let extra = state.iframe_sessions.values();
    let extra = extra.chain(&state.active_iframe_sessions);
    let extra = extra.chain(live.iter().map(|n| &n.session_id));
    for sid in extra {
        if !sessions.contains(sid) {
            sessions.push(sid.clone());
        }
    }
    let Some(p) = policy.as_ref().filter(|_| needs) else {
        let ok = disarm_cdp(state, &client, &live).await;
        state.ab_guard.sig = if ok { next_sig } else { None };
        return;
    };
    let src = cdp_preload_script(p);
    let mut ok = true;
    let tracker = &mut state.ab_guard;
    for sid in &sessions {
        ok &= tracker.sync_preload(&client, sid, &src).await;
    }
    let current: HashSet<&str> = sessions.iter().map(String::as_str).collect();
    let armed = &mut tracker.frames;
    armed.retain(|fid, (sid, _, _)| !(current.contains(sid.as_str()) && !live_ids.contains(fid)));
    for n in &live {
        let scope = guard_scope_for_origin(p, n.effective_origin.as_deref());
        ok &= tracker.sync_frame(&client, n, scope, replaced).await;
    }
    tracker.sig = if ok { next_sig } else { None };
}
async fn disarm_cdp(state: &mut DaemonState, client: &CdpClient, live: &[FrameNode]) -> bool {
    let mut ok = true;
    let tracker = &mut state.ab_guard;
    for (sid, (id, _)) in tracker.preloads.clone() {
        let removed = remove_preload(client, &sid, &id).await;
        if removed {
            tracker.preloads.remove(&sid);
        }
        ok &= removed;
    }
    for (fid, (sid, _, _)) in tracker.frames.clone() {
        let cleared = clear_frame(client, &sid, &fid).await;
        if cleared {
            tracker.frames.remove(&fid);
        }
        ok &= cleared;
    }
    for n in live {
        ok &= clear_frame(client, &n.session_id, &n.frame_id).await;
    }
    ok
}
const DISARM_DEADLINE: Duration = Duration::from_secs(3);
const SYNC_DEADLINE: Duration = Duration::from_secs(2);
const PER_CONTEXT_TIMEOUT: Duration = Duration::from_millis(400);
pub(crate) async fn disarm_all(state: &mut DaemonState) {
    if state.browser.as_ref().is_some_and(|m| m.owns_browser()) && state.bidi.is_none() {
        clear(state);
        return;
    }
    let saved = state.policy.take();
    let _ = tokio::time::timeout(DISARM_DEADLINE, sync(state)).await;
    state.policy = saved;
    clear(state);
}
fn collect_bidi_contexts(contexts: &Value, top: Option<&str>, out: &mut Vec<BidiContext>) {
    for e in contexts.as_array().into_iter().flatten() {
        let top = top.or_else(|| e["context"].as_str());
        if let Some(c) = e["context"].as_str() {
            let url = e["url"].as_str().unwrap_or("");
            out.push((c.into(), url.into(), top.unwrap_or(c).into()));
        }
        if let Some(ch) = e.get("children") {
            collect_bidi_contexts(ch, top, out);
        }
    }
}
type BidiContext = (String, String, String);
type Step<T> = Result<T, BidiStep>;
enum BidiStep {
    Failed,
    TimedOut,
}
async fn bidi_apply(ff: &BidiSession, ctx: &str, scope: GuardScope) -> Step<()> {
    let args = vec![json!(scope.key), json!(scope.mouse)];
    let bid = &ff.bidi;
    let c = bid.call_function_in_sandbox(ctx, AB_GUARD_WORLD, GUARD_INSTALL_JS, args);
    let r = tokio::time::timeout(PER_CONTEXT_TIMEOUT, c).await;
    let r = r.map_err(|_| BidiStep::TimedOut)?;
    r.map(|_| ()).map_err(|_| BidiStep::Failed)
}
async fn bidi_scope(ff: &BidiSession, p: &ActionPolicy, ctx: &str, url: &str) -> Step<GuardScope> {
    let expr = "() => ({ origin: window.origin || '', url: location.href || '' })";
    let bid = &ff.bidi;
    let call = bid.call_function_in_sandbox(ctx, AB_GUARD_WORLD, expr, vec![]);
    let r = tokio::time::timeout(PER_CONTEXT_TIMEOUT, call).await;
    let loc = r.map_err(|_| BidiStep::TimedOut)?.ok();
    let field = |k: &str| loc.as_ref().and_then(|v| v.get(k)).and_then(Value::as_str);
    let url = field("url").filter(|s| !s.is_empty()).unwrap_or(url);
    let (origin, _) = effective_frame_origin(Some(field("origin").unwrap_or("")), url, None);
    Ok(guard_scope_for_origin(p, origin.as_deref()))
}
async fn bidi_add_preload(ff: &BidiSession, decl: &str) -> Option<String> {
    let params = json!({ "functionDeclaration": decl, "sandbox": AB_GUARD_WORLD });
    let r = ff.bidi.send("script.addPreloadScript", params).await.ok()?;
    r["script"].as_str().map(str::to_string)
}
async fn sync_bidi(state: &mut DaemonState) {
    let policy = state.policy.clone();
    let Some(ff) = state.bidi.as_ref() else {
        return;
    };
    let next_sig = policy_signature(policy.as_ref());
    let t = &mut state.ab_guard;
    let replaced = t.sig.is_some() && t.sig != next_sig;
    let needs = policy.as_ref().is_some_and(policy_needs_guard);
    if !needs && t.bidi_contexts.is_empty() && t.bidi_preload.is_none() {
        t.sig = next_sig;
        return;
    }
    let mut contexts = Vec::new();
    let tree = ff.bidi.send("browsingContext.getTree", json!({}));
    let Ok(Ok(tree)) = tokio::time::timeout(Duration::from_millis(800), tree).await else {
        t.sig = None;
        return;
    };
    if let Some(c) = tree.get("contexts") {
        collect_bidi_contexts(c, None, &mut contexts);
    }
    contexts.sort_by_key(|(_, _, top)| top.as_str() != ff.contexts.active_tab());
    let Some(p) = policy.as_ref().filter(|_| needs) else {
        let ok = t.disarm_bidi(ff, &contexts).await;
        t.sig = if ok { next_sig } else { None };
        return;
    };
    let mut ok = true;
    let decl = bidi_preload_fn(p);
    if !t.preload_matches(&decl) {
        let removed = t.remove_bidi_preload(ff).await;
        if removed {
            t.bidi_preload = bidi_add_preload(ff, &decl).await.map(|id| (id, decl));
        }
        ok = removed && t.bidi_preload.is_some();
    }
    let live: HashSet<&str> = contexts.iter().map(|(c, _, _)| c.as_str()).collect();
    t.bidi_contexts.retain(|c, _| live.contains(c.as_str()));
    let mut stalled: HashSet<&str> = HashSet::new();
    let deadline = tokio::time::Instant::now() + SYNC_DEADLINE;
    for (ctx, tree_url, top) in &contexts {
        if stalled.contains(top.as_str()) {
            continue;
        }
        if tokio::time::Instant::now() >= deadline {
            ok = false;
            break;
        }
        let Ok(scope) = bidi_scope(ff, p, ctx, tree_url).await else {
            stalled.insert(top.as_str());
            ok = false;
            continue;
        };
        if !scope.active() && !replaced && !t.bidi_contexts.contains_key(ctx) {
            continue;
        }
        match bidi_apply(ff, ctx, scope).await {
            Ok(()) if scope.active() => {
                t.bidi_contexts.insert(ctx.clone(), scope);
            }
            Ok(()) => {
                t.bidi_contexts.remove(ctx);
            }
            Err(e) => {
                if !scope.active() {
                    t.bidi_contexts.insert(ctx.clone(), scope);
                }
                ok = false;
                if matches!(e, BidiStep::TimedOut) {
                    stalled.insert(top.as_str());
                }
            }
        }
    }
    t.sig = if ok { next_sig } else { None };
}
#[cfg(test)]
mod tests {
    use super::*;
    fn policy(raw: &str) -> ActionPolicy {
        ActionPolicy::from_json_str(raw).unwrap()
    }
    fn scope(p: &ActionPolicy, origin: &str) -> (bool, bool) {
        let s = guard_scope_for_origin(p, Some(origin));
        (s.key, s.mouse)
    }
    #[test]
    fn compiled_guard_matches_rust_origin_semantics() {
        let raw = r#"{"default":"allow","allow":["click"],"origins":{"https://*.example.com":{"deny":["click","fill","press"]},"https://pay.example.org:443":{"allow":["snapshot"]}}}"#;
        let allow = policy(raw);
        assert_eq!(scope(&allow, "https://example.com"), (true, true));
        assert_eq!(scope(&allow, "https://a.b.example.com"), (true, true));
        assert_eq!(scope(&allow, "https://notexample.com"), (false, false));
        assert_eq!(scope(&allow, "https://a.example.com:8443"), (false, false));
        assert_eq!(scope(&allow, "http://a.example.com"), (false, false));
        assert_eq!(scope(&allow, "https://pay.example.org"), (true, true));
        assert!(policy_needs_guard(&allow));
        let cfg = compile_config(&allow);
        assert_eq!(cfg["rules"][0]["pattern"]["hostSuffix"], "example.com");
        assert_eq!(cfg["rules"][0]["pattern"]["portDefault"], true);
        assert_eq!(cfg["rules"][0]["deny"], json!(KEY_MASK | MOUSE_MASK));
        assert_eq!(cfg["rules"][1]["pattern"]["portExact"], json!(443));
        assert_eq!(cfg["rules"][1]["hasAllow"], true);
        let raw = r#"{"default":"deny","allow":["click"],"origins":{"example.test:8443":{"allow":["fill","type","press","click"]},"https://api.example.test":{"confirm":["press"],"deny":["click"]}}}"#;
        let deny = policy(raw);
        assert_eq!(scope(&deny, "https://api.example.test"), (false, true));
        assert_eq!(scope(&deny, "https://example.test:8443"), (false, false));
        assert_eq!(scope(&deny, "https://example.test"), (true, false));
        assert_eq!(compile_config(&deny)["defaultDeny"], true);
        let overlap = r#"{"origins":{"https://*.example.com":{"deny":["fill","type"]},"https://foo.example.com":{"deny":["press"]}}}"#;
        assert!(policy_needs_guard(&policy(overlap)));
        assert!(policy_needs_guard(&policy(r#"{"deny":["press"]}"#)));
        assert!(!policy_needs_guard(&policy(r#"{"default":"allow"}"#)));
    }
}
