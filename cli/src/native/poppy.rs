//! Daemon side of `poppy join` (experimental).
//!
//! One action covers the whole join: discovery, then the one-time code is read
//! from the page, handed to the authorizer, and submitted without leaving the
//! daemon. Discovery runs inside the normal dispatch, so action policy,
//! confirmation and the session's domain allowlist apply before any request.

use std::collections::{HashMap, HashSet};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::{timeout, timeout_at, Instant};

use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use url::Url;

use super::actions::DaemonState;
use super::network::DomainFilter;

/// Marks an error string as `poppy:<code>: <message>`.
pub const ERROR_PREFIX: &str = "poppy:";

/// The endpoint page's URL and the code in its form, read from one document.
const READ_CODE: &str = "(() => ({ href: location.href, \
                      code: document.querySelector('form input[name=code]')?.value ?? null }))()";
const SUBMIT: &str = "(() => { const i = document.querySelector('form input[name=code]'); \
                      if (!i || !i.form) return false; i.form.submit(); return true; })()";

const POPPY_NET_BINDING: &str = "__agentBrowserPoppyNet";
const GUARD_EVENT_CAPACITY: usize = 256;
const MAX_BINDING_EVENTS: usize = 64;
const MAX_BINDING_PAYLOAD_BYTES: usize = 4096;
/// A document larger than this is refused rather than scanned for speculation
/// rules, since the join endpoint is a small form.
const MAX_SPECULATION_SCAN_BYTES: usize = 2 * 1024 * 1024;
const SPECULATION_BLOCK: &str =
    "The join page tried to start a speculative prefetch, which the network guard cannot hold to the address rules";
const SPECULATION_UNREADABLE_BLOCK: &str =
    "The join page could not be checked for speculative prefetches, which the network guard cannot hold to the address rules";
/// Long enough to outlast an in-flight auto-attach setup, which is itself
/// bounded by `AUTO_ATTACHED_SETUP_TIMEOUT`.
const JOIN_CONTROLS_TIMEOUT: Duration = Duration::from_secs(12);

fn generate_release_token() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::getrandom(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        bytes.copy_from_slice(&nanos.to_le_bytes());
    }
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{:02x}", b);
    }
    out
}

fn poppy_join_guard_script(release_token: &str) -> String {
    let token_json = serde_json::to_string(release_token).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        r#"(() => {{
    const _releaseToken = {token_json};
    function _agentBrowserInstallPoppyGuard() {{
        const _global = globalThis;
        if (_global.__agentBrowserPoppyGuardInstalled) return;
        _global.__agentBrowserPoppyGuardInstalled = true;
        const _baseHref = _global.location && _global.location.href ? _global.location.href : 'about:blank';
        const _restorers = [];
        let _notified = 0;
        function _remember(name, orig) {{
            const desc = Object.getOwnPropertyDescriptor(_global, name);
            _restorers.push(() => {{
                if (desc) {{
                    Object.defineProperty(_global, name, desc);
                }} else {{
                    _global[name] = orig;
                }}
            }});
        }}
        function _securityError(message) {{
            if (typeof DOMException === 'function') {{
                return new DOMException(message, 'SecurityError');
            }}
            const err = new Error(message);
            err.name = 'SecurityError';
            return err;
        }}
        function _notify(api, url) {{
            if (_notified >= {max_events}) return;
            _notified += 1;
            try {{
                if (typeof _global.__agentBrowserPoppyNet === 'function') {{
                    _global.__agentBrowserPoppyNet(JSON.stringify({{ api, url }}));
                }}
            }} catch (_) {{}}
        }}
        function _resolveUrl(raw, asWebSocket) {{
            try {{
                const u = new URL(raw, _baseHref);
                if (asWebSocket) {{
                    if (u.protocol === 'http:') u.protocol = 'ws:';
                    if (u.protocol === 'https:') u.protocol = 'wss:';
                }}
                return u.href;
            }} catch (_) {{
                return String(raw);
            }}
        }}
        if (typeof _global.WebSocket === 'function') {{
            const OrigWS = _global.WebSocket;
            _remember('WebSocket', OrigWS);
            const BlockedWS = function(url) {{
                _notify('WebSocket', _resolveUrl(url, true));
                throw _securityError('WebSocket blocked during join');
            }};
            BlockedWS.prototype = OrigWS.prototype;
            BlockedWS.CONNECTING = 0;
            BlockedWS.OPEN = 1;
            BlockedWS.CLOSING = 2;
            BlockedWS.CLOSED = 3;
            _global.WebSocket = BlockedWS;
        }}
        if (typeof _global.WebTransport === 'function') {{
            const OrigWT = _global.WebTransport;
            _remember('WebTransport', OrigWT);
            const BlockedWT = function(url) {{
                _notify('WebTransport', _resolveUrl(url, false));
                throw _securityError('WebTransport blocked during join');
            }};
            BlockedWT.prototype = OrigWT.prototype;
            _global.WebTransport = BlockedWT;
        }}
        if (typeof _global.fetch === 'function') {{
            const OrigFetch = _global.fetch;
            _remember('fetch', OrigFetch);
            _global.fetch = function(input, init) {{
                const keepalive = Boolean(
                    (init && typeof init === 'object' && init.keepalive) ||
                    (input && typeof input === 'object' && input.keepalive)
                );
                if (keepalive) {{
                    const rawUrl = typeof input === 'string'
                        ? input
                        : (input && typeof input.url === 'string' ? input.url : String(input));
                    _notify('Fetch', _resolveUrl(rawUrl, false));
                    return Promise.reject(_securityError('keepalive fetch blocked during join'));
                }}
                return OrigFetch.apply(this, arguments);
            }};
        }}
        if (_global.navigator && typeof _global.navigator.sendBeacon === 'function') {{
            const nav = _global.navigator;
            const beaconDesc = Object.getOwnPropertyDescriptor(nav, 'sendBeacon');
            _restorers.push(() => {{
                if (beaconDesc) {{
                    Object.defineProperty(nav, 'sendBeacon', beaconDesc);
                }} else {{
                    delete nav.sendBeacon;
                }}
            }});
            nav.sendBeacon = function(url) {{
                _notify('Beacon', _resolveUrl(url, false));
                return false;
            }};
        }}
        if (_global.ServiceWorkerContainer && _global.ServiceWorkerContainer.prototype && typeof _global.ServiceWorkerContainer.prototype.register === 'function') {{
            const swProto = _global.ServiceWorkerContainer.prototype;
            const swDesc = Object.getOwnPropertyDescriptor(swProto, 'register');
            _restorers.push(() => {{
                if (swDesc) {{
                    Object.defineProperty(swProto, 'register', swDesc);
                }}
            }});
            swProto.register = function(scriptURL) {{
                _notify('ServiceWorker', _resolveUrl(scriptURL, false));
                return Promise.reject(_securityError('ServiceWorker registration blocked during join'));
            }};
        }}
        function _speculationNode(node) {{
            if (!node || node.nodeType !== 1) return null;
            const tag = (node.localName || '').toLowerCase();
            const attr = function(name) {{
                return (node.getAttribute ? node.getAttribute(name) : '') || '';
            }};
            if (tag === 'script') {{
                const type = attr('type').toLowerCase().trim().split(/[\s;]/)[0];
                return type === 'speculationrules' ? node : null;
            }}
            if (tag === 'link') {{
                const rels = attr('rel').toLowerCase().split(/\s+/);
                if (rels.indexOf('prefetch') !== -1 || rels.indexOf('prerender') !== -1) {{
                    return node;
                }}
            }}
            return null;
        }}
        function _speculationIn(node) {{
            const direct = _speculationNode(node);
            if (direct) return direct;
            const found = node && node.querySelectorAll ? node.querySelectorAll('script, link') : [];
            for (let i = 0; i < found.length; i += 1) {{
                const hit = _speculationNode(found[i]);
                if (hit) return hit;
            }}
            return null;
        }}
        function _refuseSpeculation(node) {{
            const hit = _speculationIn(node);
            if (!hit) return;
            try {{ hit.remove(); }} catch (_) {{}}
            _notify('Speculation', hit.href || hit.src || '');
            throw _securityError('Speculative prefetch blocked during join');
        }}
        function _refuseSpeculationMarkup(markup) {{
            const text = String(markup || '');
            const lower = text.toLowerCase();
            if (lower.indexOf('speculationrules') === -1
                && lower.indexOf('prefetch') === -1
                && lower.indexOf('prerender') === -1) {{
                return;
            }}
            const template = _global.document && _global.document.createElement('template');
            if (!template) return;
            template.innerHTML = text;
            const hit = _speculationIn(template.content || template);
            if (!hit) return;
            _notify('Speculation', hit.href || hit.src || '');
            throw _securityError('Speculative prefetch blocked during join');
        }}
        function _checkAttribute(owner, name, value) {{
            if (name !== 'type' && name !== 'rel') return;
            const probe = {{
                nodeType: 1,
                localName: owner.localName,
                getAttribute: function(attr) {{
                    if (attr === name) return String(value);
                    return (owner.getAttribute && owner.getAttribute(attr)) || '';
                }}
            }};
            if (!_speculationNode(probe)) return;
            _notify('Speculation', '');
            throw _securityError('Speculative prefetch blocked during join');
        }}
        function _guardMethod(target, name, check) {{
            if (!target || typeof target[name] !== 'function') return;
            const orig = target[name];
            const desc = Object.getOwnPropertyDescriptor(target, name);
            _restorers.push(function() {{
                if (desc) {{
                    Object.defineProperty(target, name, desc);
                }} else {{
                    delete target[name];
                }}
            }});
            const wrapped = function() {{
                check(arguments, this);
                return orig.apply(this, arguments);
            }};
            try {{
                Object.defineProperty(target, name, {{
                    value: wrapped,
                    writable: false,
                    configurable: true,
                }});
            }} catch (_) {{
                target[name] = wrapped;
            }}
        }}
        function _checkNodeArgs(args) {{
            for (let i = 0; i < args.length; i += 1) {{
                if (args[i] && args[i].nodeType) _refuseSpeculation(args[i]);
            }}
        }}
        ['appendChild', 'insertBefore', 'replaceChild'].forEach(function(name) {{
            _guardMethod(_global.Node && _global.Node.prototype, name, _checkNodeArgs);
        }});
        ['append', 'prepend', 'before', 'after', 'replaceWith'].forEach(function(name) {{
            _guardMethod(_global.Element && _global.Element.prototype, name, _checkNodeArgs);
        }});
        if (_global.Element && _global.Element.prototype) {{
            const proto = _global.Element.prototype;
            _guardMethod(proto, 'insertAdjacentElement', function(args) {{
                if (args[1] && args[1].nodeType) _refuseSpeculation(args[1]);
            }});
            _guardMethod(proto, 'insertAdjacentHTML', function(args) {{
                _refuseSpeculationMarkup(args[1]);
            }});
            _guardMethod(proto, 'setAttribute', function(args, owner) {{
                _checkAttribute(owner, String(args[0]).toLowerCase(), args[1]);
            }});
            _guardMethod(proto, 'setAttributeNS', function(args, owner) {{
                const local = String(args[1]).toLowerCase().split(':').pop();
                _checkAttribute(owner, local, args[2]);
            }});
        }}
        if (_global.document) {{
            ['write', 'writeln'].forEach(function(name) {{
                _guardMethod(_global.document, name, function(args) {{
                    for (let i = 0; i < args.length; i += 1) _refuseSpeculationMarkup(args[i]);
                }});
            }});
        }}
        if (_global.MutationObserver && _global.document) {{
            const _observer = new _global.MutationObserver(function(records) {{
                records.forEach(function(record) {{
                    if (record.type === 'attributes') {{
                        const hit = _speculationNode(record.target);
                        if (!hit) return;
                        try {{ hit.remove(); }} catch (_) {{}}
                        _notify('Speculation', hit.href || hit.src || '');
                        return;
                    }}
                    record.addedNodes.forEach(function(node) {{
                        const hit = _speculationIn(node);
                        if (!hit) return;
                        try {{ hit.remove(); }} catch (_) {{}}
                        _notify('Speculation', hit.href || hit.src || '');
                    }});
                }});
            }});
            _observer.observe(_global.document, {{
                childList: true,
                subtree: true,
                attributes: true,
                attributeFilter: ['type', 'rel'],
            }});
            _restorers.push(function() {{ _observer.disconnect(); }});
        }}
        function _blockCtor(name, api) {{
            if (typeof _global[name] !== 'function') return;
            const orig = _global[name];
            const desc = Object.getOwnPropertyDescriptor(_global, name);
            if (desc && desc.configurable === false && desc.writable === false) return;
            _remember(name, orig);
            const Blocked = function(firstArg) {{
                if (api) _notify(api, _resolveUrl(firstArg, false));
                throw _securityError(name + ' blocked during join');
            }};
            Object.defineProperty(Blocked, 'prototype', {{
                value: Object.freeze(Object.create(null)),
                writable: false
            }});
            try {{
                Object.defineProperty(_global, name, {{
                    value: Blocked,
                    writable: false,
                    configurable: true
                }});
            }} catch (_) {{
                _global[name] = Blocked;
            }}
        }}
        _blockCtor('RTCPeerConnection', null);
        _blockCtor('webkitRTCPeerConnection', null);
        _blockCtor('SharedWorker', 'SharedWorker');
        _blockCtor('Worker', 'Worker');
        try {{
            Object.defineProperty(_global, '__agentBrowserPoppyRelease', {{
                value: function(token) {{
                    if (token !== _releaseToken) return false;
                    while (_restorers.length > 0) {{
                        try {{ _restorers.pop()(); }} catch (_) {{}}
                    }}
                    try {{ delete _global.__agentBrowserPoppyGuardInstalled; }} catch (_) {{ _global.__agentBrowserPoppyGuardInstalled = false; }}
                    try {{ delete _global.__agentBrowserPoppyRelease; }} catch (_) {{}}
                    return true;
                }},
                writable: false,
                configurable: true,
                enumerable: false
            }});
        }} catch (_) {{}}
    }}
    _agentBrowserInstallPoppyGuard();
}})()"#,
        token_json = token_json,
        max_events = MAX_BINDING_EVENTS,
    )
}

/// Recorded address-space reports, keyed by session and network request id, so
/// two sessions cannot answer for each other.
type AddressSpaces = HashMap<(String, String), Vec<(i64, bool)>>;

/// Whether a response header list can start a speculative request that the Fetch
/// pause never sees: a `Speculation-Rules` header, or a `Link` header with a
/// prefetch or prerender relation.
fn headers_start_speculation(headers: Option<&Value>) -> bool {
    let Some(list) = headers.and_then(Value::as_array) else {
        return false;
    };
    list.iter().any(|header| {
        let name = header
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if name.eq_ignore_ascii_case("speculation-rules") {
            return true;
        }
        name.eq_ignore_ascii_case("link")
            && header
                .get("value")
                .and_then(Value::as_str)
                .is_some_and(link_rel_speculates)
    })
}

/// Whether a `Link` header value names a prefetch or prerender relation. Each
/// entry is `<uri-reference>; param=value`, so only the parameters after the
/// closing `>` are inspected: a `?rel=prefetch` inside the URI is not a
/// relation.
fn link_rel_speculates(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    let mut rest = lower.as_str();
    while let Some(close) = rest.find('>') {
        let after = &rest[close + 1..];
        let entry = match after.find('<') {
            Some(next) => &after[..next],
            None => after,
        };
        if rel_parameter_speculates(entry) {
            return true;
        }
        rest = after;
    }
    false
}

/// Whether the parameters of one link entry name a prefetch or prerender
/// relation.
fn rel_parameter_speculates(entry: &str) -> bool {
    for parameter in entry.split(';') {
        let parameter = parameter.trim();
        let Some(value) = parameter.strip_prefix("rel") else {
            continue;
        };
        let Some(value) = value.trim_start().strip_prefix('=') else {
            continue;
        };
        let value = value.trim();
        let tokens = match value.chars().next() {
            Some(quote @ ('"' | '\'')) => value[1..].split(quote).next().unwrap_or_default(),
            _ => value
                .split(|c: char| c.is_whitespace() || c == ',')
                .next()
                .unwrap_or_default(),
        };
        if tokens
            .split_ascii_whitespace()
            .any(|token| token == "prefetch" || token == "prerender")
        {
            return true;
        }
    }
    false
}

fn response_has_location_header(headers: Option<&Value>) -> bool {
    let Some(entries) = headers.and_then(Value::as_array) else {
        return false;
    };
    entries.iter().any(|header| {
        header
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| name.eq_ignore_ascii_case("location"))
            && header
                .get("value")
                .and_then(Value::as_str)
                .is_some_and(|value| !value.trim().is_empty())
    })
}

/// Whether a response is a document whose body can carry markup. Bodyless
/// responses and confirmed redirects (301/302/303/307/308 with a Location
/// header) cannot; renderable error pages and non-redirect 3xx responses
/// (such as 300 Multiple Choices) can.
fn document_body_is_scannable(params: &Value) -> bool {
    let status = params
        .get("responseStatusCode")
        .and_then(Value::as_i64)
        .unwrap_or_default();
    let is_confirmed_redirect = matches!(status, 301 | 302 | 303 | 307 | 308)
        && response_has_location_header(params.get("responseHeaders"));
    !matches!(status, 100..=199 | 204 | 205 | 304)
        && !is_confirmed_redirect
        && params.get("responseErrorReason").is_none()
}

fn is_ascii_superset_charset(raw: &str) -> bool {
    let normalized = raw
        .trim()
        .trim_matches(|c| c == '"' || c == '\'')
        .trim()
        .to_ascii_lowercase();
    matches!(
        normalized.as_str(),
        "" | "utf-8" | "utf8" | "us-ascii" | "ascii" | "iso-8859-1" | "latin1" | "windows-1252"
    )
}

/// Splits a MIME header or `<meta content>` value on `;` outside double-quoted
/// parameters and checks every `charset` parameter. Fails closed if any
/// declared charset is not an ASCII superset.
fn has_unsupported_charset_in_segments(value: &str, skip_first_segment: bool) -> bool {
    let bytes = value.as_bytes();
    let mut i = 0;
    let mut first_segment = skip_first_segment;
    while i < bytes.len() {
        let start = i;
        let mut in_quotes = false;
        let mut escaped = false;
        while i < bytes.len() {
            let b = bytes[i];
            if in_quotes {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    in_quotes = false;
                }
            } else if b == b'"' {
                in_quotes = true;
            } else if b == b';' {
                break;
            }
            i += 1;
        }
        let segment = &value[start..i];
        if i < bytes.len() && bytes[i] == b';' {
            i += 1;
        }
        if first_segment {
            first_segment = false;
            continue;
        }
        let Some((name, val)) = segment.split_once('=') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("charset") && !is_ascii_superset_charset(val) {
            return true;
        }
    }
    false
}

fn content_type_has_unsupported_charset(value: &str) -> bool {
    has_unsupported_charset_in_segments(value, true)
}

/// Checks HTML's `<meta http-equiv="content-type" content="...">` charset
/// extraction rules, which allow `charset=...` at the start without a leading
/// MIME type or preceded by whitespace/semicolons.
fn meta_content_has_unsupported_charset(value: &str) -> bool {
    if has_unsupported_charset_in_segments(value, false) {
        return true;
    }
    let lower = value.to_ascii_lowercase();
    let mut rest = lower.as_str();
    while let Some(pos) = rest.find("charset") {
        let after = &rest[pos + "charset".len()..];
        let trimmed = after.trim_start();
        if let Some(val_part) = trimmed.strip_prefix('=') {
            let val_part = val_part.trim_start();
            let charset = match val_part.as_bytes().first() {
                Some(&q @ (b'"' | b'\'')) => {
                    val_part[1..].split(q as char).next().unwrap_or_default()
                }
                _ => val_part
                    .split(|c: char| c.is_ascii_whitespace() || c == ';')
                    .next()
                    .unwrap_or_default(),
            };
            if !is_ascii_superset_charset(charset) {
                return true;
            }
        }
        rest = after;
    }
    false
}

/// Whether response headers declare a non-ASCII-superset document charset
/// (such as UTF-16 or ISO-2022-JP) that could hide HTML markup from an ASCII
/// byte scan.
fn headers_have_unsupported_charset(headers: Option<&Value>) -> bool {
    let Some(entries) = headers.and_then(Value::as_array) else {
        return false;
    };
    for header in entries {
        let Some(name) = header.get("name").and_then(Value::as_str) else {
            continue;
        };
        if !name.eq_ignore_ascii_case("content-type") {
            continue;
        }
        let Some(value) = header.get("value").and_then(Value::as_str) else {
            continue;
        };
        if content_type_has_unsupported_charset(value) {
            return true;
        }
    }
    false
}

/// The text of a `Fetch.getResponseBody` result, decoded when it is base64.
/// Returns `None` (fail closed) for oversized bodies, UTF-16/UTF-32 BOMs, or
/// NUL bytes so non-ASCII-superset encodings cannot smuggle markup past the
/// scanner.
fn response_body_text(body: &Value) -> Option<String> {
    use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
    let encoded = body.get("body").and_then(Value::as_str)?;
    let raw_bytes: Vec<u8> = if body.get("base64Encoded").and_then(Value::as_bool) == Some(true) {
        BASE64.decode(encoded).ok()?
    } else {
        encoded.as_bytes().to_vec()
    };
    if raw_bytes.len() > MAX_SPECULATION_SCAN_BYTES {
        return None;
    }
    if raw_bytes.starts_with(&[0xFF, 0xFE])
        || raw_bytes.starts_with(&[0xFE, 0xFF])
        || raw_bytes.starts_with(&[0x00, 0x00, 0xFE, 0xFF])
        || raw_bytes.contains(&0x00)
    {
        return None;
    }
    let slice = raw_bytes
        .strip_prefix(&[0xEF, 0xBB, 0xBF])
        .unwrap_or(&raw_bytes);
    Some(String::from_utf8_lossy(slice).into_owned())
}

/// Parses the next HTML5 attribute from `rest` starting at `*i` (inside a start
/// tag after its tag name). Follows HTML5 §13.2.5.32 so an unexpected leading
/// `=` starts an attribute name rather than swallowing the next attribute.
/// Returns `None` once the tag closes (`>`) or input ends.
fn next_html_attr<'a>(rest: &'a str, i: &mut usize) -> Option<(&'a str, Option<&'a str>)> {
    let bytes = rest.as_bytes();
    while *i < bytes.len() && (bytes[*i].is_ascii_whitespace() || bytes[*i] == b'/') {
        *i += 1;
    }
    if *i >= bytes.len() {
        return None;
    }
    if bytes[*i] == b'>' {
        *i += 1;
        return None;
    }
    let name_start = *i;
    if bytes[*i] == b'=' {
        *i += 1;
    }
    while *i < bytes.len()
        && !bytes[*i].is_ascii_whitespace()
        && !matches!(bytes[*i], b'=' | b'/' | b'>')
    {
        *i += 1;
    }
    let attr_name = &rest[name_start..*i];
    while *i < bytes.len() && bytes[*i].is_ascii_whitespace() {
        *i += 1;
    }
    let raw_value = if *i < bytes.len() && bytes[*i] == b'=' {
        *i += 1;
        while *i < bytes.len() && bytes[*i].is_ascii_whitespace() {
            *i += 1;
        }
        if *i < bytes.len() && matches!(bytes[*i], b'"' | b'\'') {
            let quote = bytes[*i];
            *i += 1;
            let val_start = *i;
            while *i < bytes.len() && bytes[*i] != quote {
                *i += 1;
            }
            let val = &rest[val_start..*i];
            if *i < bytes.len() {
                *i += 1;
            }
            Some(val)
        } else {
            let val_start = *i;
            while *i < bytes.len() && !bytes[*i].is_ascii_whitespace() && bytes[*i] != b'>' {
                *i += 1;
            }
            Some(&rest[val_start..*i])
        }
    } else {
        None
    };
    Some((attr_name, raw_value))
}

/// Scans one HTML start tag (after its tag name) respecting single- and
/// double-quoted attribute values so `>` inside quotes does not end the tag
/// and arbitrarily long tags are scanned in linear time.
/// Returns `(bytes_consumed_in_rest, target_attr_matches)`.
fn scan_start_tag_for_attr(
    rest: &str,
    name_len: usize,
    attr: &str,
    values: &[&str],
) -> (usize, bool) {
    let mut i = name_len;
    let mut matched = false;
    while let Some((attr_name, raw_value)) = next_html_attr(rest, &mut i) {
        if !matched && attr_name.eq_ignore_ascii_case(attr) {
            if let Some(raw) = raw_value {
                let decoded = decode_html_entities(raw).to_ascii_lowercase();
                if decoded
                    .split_ascii_whitespace()
                    .any(|token| values.contains(&token))
                {
                    matched = true;
                }
            }
        }
    }
    (i, matched)
}

/// Scans one `<meta ...>` start tag and returns `(bytes_consumed, unsupported_charset)`.
/// Checks every `charset` and every `content` attribute (failing closed on duplicates).
fn scan_meta_tag_for_unsupported_charset(rest: &str, name_len: usize) -> (usize, bool) {
    let mut i = name_len;
    let mut is_content_type = false;
    let mut content_values: Vec<String> = Vec::new();
    let mut unsupported = false;
    while let Some((attr_name, raw_value)) = next_html_attr(rest, &mut i) {
        if let Some(raw) = raw_value {
            let decoded = decode_html_entities(raw);
            if attr_name.eq_ignore_ascii_case("charset") {
                if !is_ascii_superset_charset(&decoded) {
                    unsupported = true;
                }
            } else if attr_name.eq_ignore_ascii_case("http-equiv") {
                if decoded.trim().eq_ignore_ascii_case("content-type") {
                    is_content_type = true;
                }
            } else if attr_name.eq_ignore_ascii_case("content") {
                content_values.push(decoded);
            }
        }
    }
    if !unsupported && is_content_type {
        for content in &content_values {
            if meta_content_has_unsupported_charset(content) {
                unsupported = true;
                break;
            }
        }
    }
    (i, unsupported)
}

fn tag_is_self_closing(tag: &str) -> bool {
    tag.strip_suffix('>')
        .is_some_and(|inner| inner.ends_with('/'))
}

fn skip_start_tag(rest: &str, name_len: usize) -> usize {
    let mut i = name_len;
    while next_html_attr(rest, &mut i).is_some() {}
    i
}

/// Decodes the character references a document can use to hide an attribute
/// value, including semicolon-less numeric references (`&#115`, `&#x73`) and
/// arbitrary leading zeros (`&#0000115`) accepted by HTML5.
fn decode_html_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find('&') {
        out.push_str(&rest[..index]);
        let entity = &rest[index..];
        match decode_entity(entity) {
            Some((decoded, consumed)) => {
                out.push(decoded);
                rest = &entity[consumed..];
            }
            None => {
                out.push('&');
                rest = &entity[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The character and byte length of one character reference at the start of
/// `entity`, which begins with `&`. Numeric references accept an optional
/// trailing semicolon and arbitrary leading zeros per HTML5.
fn decode_entity(entity: &str) -> Option<(char, usize)> {
    let body = entity.get(1..)?;
    let (digits, radix, prefix) =
        if let Some(hex) = body.strip_prefix("#x").or_else(|| body.strip_prefix("#X")) {
            (hex, 16u32, 2usize)
        } else if let Some(decimal) = body.strip_prefix('#') {
            (decimal, 10u32, 1usize)
        } else {
            for (name, value) in [
                ("quot", '"'),
                ("apos", '\''),
                ("amp", '&'),
                ("lt", '<'),
                ("gt", '>'),
                ("tab", '\t'),
                ("newline", '\n'),
                ("nbsp", '\u{00A0}'),
            ] {
                if body
                    .get(..name.len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(name))
                    && body.as_bytes().get(name.len()) == Some(&b';')
                {
                    return Some((value, 1 + name.len() + 1));
                }
            }
            return None;
        };
    let end = digits
        .find(|c: char| !c.is_digit(radix))
        .unwrap_or(digits.len());
    if end == 0 {
        return None;
    }
    let has_semicolon = digits.as_bytes().get(end) == Some(&b';');
    let consumed = 1 + prefix + end + usize::from(has_semicolon);
    let trimmed = digits[..end].trim_start_matches('0');
    let ch = if trimmed.is_empty() {
        '\u{FFFD}'
    } else {
        u32::from_str_radix(trimmed, radix)
            .ok()
            .and_then(char::from_u32)
            .unwrap_or('\u{FFFD}')
    };
    Some((ch, consumed))
}

fn tag_name_matches(rest: &str, name: &str) -> bool {
    let prefix_len = 1 + name.len();
    rest.get(1..prefix_len)
        .is_some_and(|tag| tag.eq_ignore_ascii_case(name))
        && rest
            .as_bytes()
            .get(prefix_len)
            .is_some_and(|b| b.is_ascii_whitespace() || matches!(b, b'/' | b'>'))
}

/// Length of an HTML5 comment starting with `<!--`, handling abrupt closings
/// (`<!-->`, `<!--->`) and incorrectly-closed comments (`--!>`) in a single
/// forward scan so repeated comments stay strictly O(n).
fn html5_comment_len(rest: &str) -> usize {
    let bytes = rest.as_bytes();
    if bytes.get(4) == Some(&b'>') {
        return 5;
    }
    if bytes.get(4..6) == Some(b"->") {
        return 6;
    }
    let mut i = 4;
    while i + 2 < bytes.len() {
        if bytes[i] == b'-' && bytes[i + 1] == b'-' {
            if bytes[i + 2] == b'>' {
                return i + 3;
            }
            if i + 3 < bytes.len() && bytes[i + 2] == b'!' && bytes[i + 3] == b'>' {
                return i + 4;
            }
        }
        i += 1;
    }
    bytes.len()
}

/// Advances past rawtext/RCDATA body content until the matching `</tag_name`
/// end tag closes (or EOF).
fn skip_rawtext_body(rest: &str, tag_name: &str) -> usize {
    let mut i = 0;
    while i < rest.len() {
        let Some(offset) = rest[i..].find("</") else {
            return rest.len();
        };
        i += offset;
        let candidate = &rest[i + 2..];
        if candidate
            .get(..tag_name.len())
            .is_some_and(|name| name.eq_ignore_ascii_case(tag_name))
            && candidate
                .as_bytes()
                .get(tag_name.len())
                .is_some_and(|b| b.is_ascii_whitespace() || matches!(b, b'/' | b'>'))
        {
            if let Some(gt) = candidate[tag_name.len()..].find('>') {
                return i + 2 + tag_name.len() + gt + 1;
            }
            return rest.len();
        }
        i += 2;
    }
    rest.len()
}

fn rawtext_tag_name(rest: &str) -> Option<&'static str> {
    [
        "style", "textarea", "title", "xmp", "iframe", "noembed", "noframes",
    ]
    .into_iter()
    .find(|&tag| tag_name_matches(rest, tag))
}

fn end_tag_name_matches(rest: &str, name: &str) -> bool {
    let prefix_len = 2 + name.len();
    rest.starts_with("</")
        && rest
            .get(2..prefix_len)
            .is_some_and(|tag| tag.eq_ignore_ascii_case(name))
        && rest
            .as_bytes()
            .get(prefix_len)
            .is_some_and(|b| b.is_ascii_whitespace() || matches!(b, b'/' | b'>'))
}

/// Pass 1 (O(n)): HTML5-aware scan that tracks real comments, foreign content
/// (`<svg>`/`<math>` with self-closing tags and `<![CDATA[...]]>`), rawtext
/// elements, and quoted start-tag attributes so fake tag fragments inside
/// comments, JS strings, `<textarea>`, or other tag attributes cannot consume
/// later real tags.
fn html_declares_speculation_html5(body: &str) -> bool {
    let mut index = 0;
    let mut foreign_depth: usize = 0;
    while index < body.len() {
        let Some(offset) = body[index..].find('<') else {
            return false;
        };
        index += offset;
        let rest = &body[index..];
        if rest.starts_with("<!--") {
            index += html5_comment_len(rest);
            continue;
        }
        if foreign_depth > 0 {
            if let Some(after_cdata) = rest.strip_prefix("<![CDATA[") {
                match after_cdata.find("]]>") {
                    Some(end) => {
                        index += 9 + end + 3;
                        continue;
                    }
                    None => return false,
                }
            }
        }
        if rest.starts_with("</") {
            if end_tag_name_matches(rest, "svg") || end_tag_name_matches(rest, "math") {
                foreign_depth = foreign_depth.saturating_sub(1);
            }
            match rest.find('>') {
                Some(gt) => {
                    index += gt + 1;
                    continue;
                }
                None => return false,
            }
        }
        if rest.starts_with("<!") {
            match rest.find('>') {
                Some(gt) => {
                    index += gt + 1;
                    continue;
                }
                None => return false,
            }
        }
        if tag_name_matches(rest, "svg") || tag_name_matches(rest, "math") {
            let name_len = if tag_name_matches(rest, "svg") { 4 } else { 5 };
            let consumed = skip_start_tag(rest, name_len);
            if !tag_is_self_closing(&rest[..consumed]) {
                foreign_depth += 1;
            }
            index += consumed.max(1);
            continue;
        }
        if tag_name_matches(rest, "meta") {
            let (consumed, unsupported) = scan_meta_tag_for_unsupported_charset(rest, 5);
            if unsupported {
                return true;
            }
            index += consumed.max(1);
            continue;
        }
        if tag_name_matches(rest, "script") {
            let (consumed, matched) =
                scan_start_tag_for_attr(rest, 7, "type", &["speculationrules"]);
            if matched {
                return true;
            }
            let self_closing = foreign_depth > 0 && tag_is_self_closing(&rest[..consumed]);
            index += consumed.max(1);
            if !self_closing && index < body.len() {
                index += skip_rawtext_body(&body[index..], "script");
            }
            continue;
        }
        if tag_name_matches(rest, "link") {
            let (consumed, matched) =
                scan_start_tag_for_attr(rest, 5, "rel", &["prefetch", "prerender"]);
            if matched {
                return true;
            }
            index += consumed.max(1);
            continue;
        }
        if let Some(raw_tag) = rawtext_tag_name(rest) {
            let consumed = skip_start_tag(rest, 1 + raw_tag.len());
            index += consumed.max(1);
            if foreign_depth == 0 && index < body.len() {
                index += skip_rawtext_body(&body[index..], raw_tag);
            }
            continue;
        }
        // Any other HTML start tag `<tag ...>`: advance across its quoted
        // attributes so `<div data-x='<script x="'>` does not leave a stray
        // open quote to collide with later tags.
        let bytes = rest.as_bytes();
        if bytes.get(1).is_some_and(u8::is_ascii_alphabetic) {
            let mut name_end = 2;
            while name_end < bytes.len()
                && !bytes[name_end].is_ascii_whitespace()
                && !matches!(bytes[name_end], b'/' | b'>')
            {
                name_end += 1;
            }
            index += skip_start_tag(rest, name_end).max(1);
            continue;
        }
        index += 1;
    }
    false
}

/// Pass 2 (O(n)): comment- and rawtext-oblivious fail-closed safety net bounded
/// at each `>` so no open quote inside a comment or escaped script block can
/// ever skip across a `>` into a following real tag. Only searches for `>` on
/// candidate `<meta`/`<script`/`<link` tags, and exits on EOF with no `>`.
fn html_declares_speculation_flat(body: &str) -> bool {
    let mut index = 0;
    while index < body.len() {
        let Some(offset) = body[index..].find('<') else {
            return false;
        };
        index += offset;
        let rest = &body[index..];
        enum Candidate {
            Meta,
            Script,
            Link,
        }
        let candidate = if tag_name_matches(rest, "meta") {
            Candidate::Meta
        } else if tag_name_matches(rest, "script") {
            Candidate::Script
        } else if tag_name_matches(rest, "link") {
            Candidate::Link
        } else {
            index += 1;
            continue;
        };
        let (tag_end, has_gt) = match rest.find('>') {
            Some(gt) => (gt + 1, true),
            None => (rest.len(), false),
        };
        let tag_slice = &rest[..tag_end];
        let hit = match candidate {
            Candidate::Meta => scan_meta_tag_for_unsupported_charset(tag_slice, 5).1,
            Candidate::Script => {
                scan_start_tag_for_attr(tag_slice, 7, "type", &["speculationrules"]).1
            }
            Candidate::Link => {
                scan_start_tag_for_attr(tag_slice, 5, "rel", &["prefetch", "prerender"]).1
            }
        };
        if hit {
            return true;
        }
        if !has_gt {
            return false;
        }
        index += tag_end.max(1);
    }
    false
}

/// Whether a document's own markup declares speculation rules, a prefetch or
/// prerender link, or an unsupported `<meta charset>` switch. Runs both an
/// HTML5-aware pass (comments, rawtext, quote-aware `>`) and a `>`-bounded
/// fail-closed pass so neither quoted `>` nor comment/rawtext recovery can hide
/// a tag.
fn html_declares_speculation(body: &str) -> bool {
    html_declares_speculation_html5(body) || html_declares_speculation_flat(body)
}

pub(super) fn fetch_enable_params(handle_auth_requests: bool) -> Value {
    let mut params = json!({
        "patterns": [
            { "urlPattern": "*" },
            { "urlPattern": "*", "requestStage": "Response" },
        ]
    });
    if handle_auth_requests {
        params["handleAuthRequests"] = json!(true);
    }
    params
}

const RESPONSE_WAIT: Duration = Duration::from_secs(1);

fn fail(code: &str, message: impl std::fmt::Display) -> String {
    format!("{}{}: {}", ERROR_PREFIX, code, message)
}

/// Holds every request of the join tab to the endpoint's address rules while
/// the join runs. The fetch handler asks it before a request, a redirect hop
/// included, is sent, and fails a refused one, so nothing reaches the refused
/// address. The first refusal fails the join.
#[derive(Clone)]
pub struct JoinGuard {
    sessions: Arc<Mutex<HashSet<String>>>,
    guard_scripts: Arc<Mutex<Vec<(String, String)>>>,
    release_token: String,
    binding_events: Arc<AtomicUsize>,
    local: bool,
    deadline: Instant,
    blocked: Arc<Mutex<Option<String>>>,
    spaces: Arc<Mutex<AddressSpaces>>,
    /// The address the browser connected to for a response, keyed the same way,
    /// so a missing address-space report still has evidence.
    remotes: Arc<Mutex<HashMap<(String, String), String>>>,
    recorded: Arc<tokio::sync::Notify>,
    code: Arc<Mutex<Option<String>>>,
    phase: Arc<Mutex<GuardPhase>>,
    /// Serializes installing join controls, removing them, and teardown, so no
    /// setup can resume a target after teardown begins.
    controls: Arc<tokio::sync::Mutex<()>>,
}

/// Where a join is in its lifecycle. Targets may only join while `Active`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GuardPhase {
    Active,
    TearingDown,
    Released,
}

/// What happened to a target that attached while a join was tracked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AdoptOutcome {
    /// The join is running and now covers this target.
    Active,
    /// The join is being torn down; the target must stay paused.
    TearingDown,
    /// The join finished; the target is an ordinary one.
    Released,
}

impl JoinGuard {
    /// Builds a guard for tests in sibling modules.
    #[cfg(test)]
    pub fn for_test(session_id: &str) -> Self {
        Self::new(session_id, false, Instant::now() + Duration::from_secs(30))
    }

    fn new(session_id: &str, local: bool, deadline: Instant) -> Self {
        Self {
            sessions: Arc::new(Mutex::new(HashSet::from([session_id.to_string()]))),
            guard_scripts: Arc::default(),
            release_token: generate_release_token(),
            binding_events: Arc::new(AtomicUsize::new(0)),
            local,
            deadline,
            blocked: Arc::default(),
            spaces: Arc::default(),
            remotes: Arc::default(),
            recorded: Arc::default(),
            code: Arc::default(),
            phase: Arc::new(Mutex::new(GuardPhase::Active)),
            controls: Arc::default(),
        }
    }

    pub(super) fn phase(&self) -> GuardPhase {
        *self.phase.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Marks the join as tearing down. It holds the controls gate, so when it
    /// returns no in-flight setup can still be installing or resuming a target.
    pub(super) async fn begin_teardown(&self) {
        let _gate = self.controls.clone().lock_owned().await;
        let mut phase = self.phase.lock().unwrap_or_else(|e| e.into_inner());
        if *phase == GuardPhase::Active {
            *phase = GuardPhase::TearingDown;
        }
    }

    pub(super) fn is_tearing_down(&self) -> bool {
        self.phase() == GuardPhase::TearingDown
    }

    /// Marks the join over, so no session installs join controls after this.
    pub(super) fn release(&self) {
        *self.phase.lock().unwrap_or_else(|e| e.into_inner()) = GuardPhase::Released;
    }

    /// Returns the lock that installing and removing join controls share. Both
    /// sides hold it across their awaits, and teardown takes it too.
    pub(super) async fn controls_gate(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.controls.clone().lock_owned().await
    }

    pub(super) async fn install_session_guard(
        &self,
        client: &super::cdp::client::CdpClient,
        session_id: &str,
        worker_like: bool,
    ) -> Result<(), String> {
        let block_ws = client
            .send_command(
                "Network.setBlockedURLs",
                Some(json!({ "urls": ["ws://*", "wss://*"] })),
                Some(session_id),
            )
            .await;
        if !worker_like {
            block_ws?;
            let _ = client
                .send_command(
                    "Network.setBypassServiceWorker",
                    Some(json!({ "bypass": true })),
                    Some(session_id),
                )
                .await;
            client
                .send_command(
                    "Runtime.addBinding",
                    Some(json!({ "name": POPPY_NET_BINDING })),
                    Some(session_id),
                )
                .await?;
            let script = poppy_join_guard_script(&self.release_token);
            let added = client
                .send_command(
                    "Page.addScriptToEvaluateOnNewDocument",
                    Some(json!({ "source": script })),
                    Some(session_id),
                )
                .await?;
            if let Some(id) = added.get("identifier").and_then(Value::as_str) {
                self.guard_scripts
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((session_id.to_string(), id.to_string()));
            }
        }
        Ok(())
    }

    /// Removes the join's per-session controls. The caller holds the controls
    /// gate. Returns every removal error so the caller can surface it; recorded
    /// script ids are kept when a removal fails.
    async fn remove_session_guards(
        &self,
        client: &super::cdp::client::CdpClient,
        release_constructors: bool,
    ) -> Vec<String> {
        let scripts = self
            .guard_scripts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut errors = Vec::new();
        for (sid, identifier) in &scripts {
            if let Err(error) = client
                .send_command(
                    "Page.removeScriptToEvaluateOnNewDocument",
                    Some(json!({ "identifier": identifier })),
                    Some(sid),
                )
                .await
            {
                note_guard_removal_error(&mut errors, sid, &error);
            }
        }
        let release_expr = if release_constructors {
            let token_json =
                serde_json::to_string(&self.release_token).unwrap_or_else(|_| "\"\"".to_string());
            Some(format!(
                "typeof globalThis.__agentBrowserPoppyRelease === 'function' && globalThis.__agentBrowserPoppyRelease({token_json})"
            ))
        } else {
            None
        };
        for sid in self.all_sessions() {
            if let Err(error) = client
                .send_command(
                    "Network.setBlockedURLs",
                    Some(json!({ "urls": [] })),
                    Some(&sid),
                )
                .await
            {
                note_guard_removal_error(&mut errors, &sid, &error);
            }
            let _ = client
                .send_command(
                    "Network.setBypassServiceWorker",
                    Some(json!({ "bypass": false })),
                    Some(&sid),
                )
                .await;
            if let Err(error) = client
                .send_command(
                    "Runtime.removeBinding",
                    Some(json!({ "name": POPPY_NET_BINDING })),
                    Some(&sid),
                )
                .await
            {
                note_guard_removal_error(&mut errors, &sid, &error);
            }
            if let Some(expr) = release_expr.as_deref() {
                let _ = client
                    .send_command(
                        "Runtime.evaluate",
                        Some(json!({ "expression": expr })),
                        Some(&sid),
                    )
                    .await;
            }
        }
        if errors.is_empty() {
            self.guard_scripts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
        errors
    }

    fn all_sessions(&self) -> HashSet<String> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn redact(&self, message: String) -> String {
        match self
            .code
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_deref()
        {
            Some(code) => message.replace(code, "[redacted]"),
            None => message,
        }
    }

    fn record_address_space(&self, session_id: &str, params: &Value) {
        let Some(network_id) = params.get("requestId").and_then(Value::as_str) else {
            return;
        };
        let status = params
            .get("statusCode")
            .and_then(Value::as_i64)
            .unwrap_or_default();
        let space = params
            .get("resourceIPAddressSpace")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let admitted = match crate::poppy::check_address_space(space, self.local) {
            Ok(()) => true,
            Err(e) => {
                self.block(e.message);
                false
            }
        };
        self.spaces
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry((session_id.to_string(), network_id.to_string()))
            .or_default()
            .push((status, admitted));
        self.recorded.notify_waiters();
    }

    /// Records the address the browser connected to for one response.
    fn record_remote_address(&self, session_id: &str, params: &Value) {
        let Some(network_id) = params.get("requestId").and_then(Value::as_str) else {
            return;
        };
        let Some(remote) = params
            .get("response")
            .and_then(|response| response.get("remoteIPAddress"))
            .and_then(Value::as_str)
        else {
            return;
        };
        self.remotes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry((session_id.to_string(), network_id.to_string()))
            .or_insert_with(|| remote.to_string());
    }

    /// The refusal for a response whose address the join must not reach, from
    /// the address the browser reported connecting to.
    fn refused_remote(&self, session_id: &str, network_id: &str) -> Option<String> {
        let remotes = self.remotes.lock().unwrap_or_else(|e| e.into_inner());
        let remote = remotes.get(&(session_id.to_string(), network_id.to_string()))?;
        crate::poppy::connected_address_refused(remote, self.local).map(|ip| {
            format!("The browser connected to the non-public address {ip} during the join")
        })
    }

    fn response_verdict(&self, session_id: &str, network_id: &str, status: i64) -> Option<bool> {
        let spaces = self.spaces.lock().unwrap_or_else(|e| e.into_inner());
        let hops = spaces.get(&(session_id.to_string(), network_id.to_string()))?;
        if hops.iter().any(|(_, admitted)| !admitted) {
            return Some(false);
        }
        hops.iter().any(|(s, _)| *s == status).then_some(true)
    }

    pub(super) async fn admits_response(
        &self,
        session_id: &str,
        network_id: &str,
        status: Option<i64>,
    ) -> bool {
        let Some(status) = status.filter(|_| !self.local) else {
            return true;
        };
        let wait_until = self.deadline.min(Instant::now() + RESPONSE_WAIT);
        loop {
            let recorded = self.recorded.notified();
            tokio::pin!(recorded);
            recorded.as_mut().enable();
            if let Some(verdict) = self.response_verdict(session_id, network_id, status) {
                return verdict;
            }
            if timeout_at(wait_until, recorded).await.is_err() {
                if let Some(verdict) = self.response_verdict(session_id, network_id, status) {
                    return verdict;
                }
                // No address-space report arrived. A proxy reports `Unknown`
                // explicitly, and a cache or data URL has no network hop, but a
                // response the browser connected to a non-public address for is
                // refused on that evidence instead of being delivered.
                if let Some(message) = self.refused_remote(session_id, network_id) {
                    self.block(message);
                    return false;
                }
                return true;
            }
        }
    }

    /// Whether a response can start a speculative request that the Fetch pause
    /// never sees. Chrome prefetches from a `Speculation-Rules` header, a
    /// `Link: rel=prefetch` header, or a document's own markup without asking
    /// Fetch first, so the only safe answer is to fail the response. The
    /// `Preload` domain only reports rule sets, so it cannot enforce this.
    pub(super) async fn blocks_speculation(
        &self,
        client: &super::cdp::client::CdpClient,
        session_id: &str,
        params: &Value,
    ) -> bool {
        let headers = params.get("responseHeaders");
        if headers_start_speculation(headers) {
            self.block(SPECULATION_BLOCK.to_string());
            return true;
        }
        if params.get("resourceType").and_then(Value::as_str) != Some("Document") {
            return false;
        }
        if !document_body_is_scannable(params) {
            return false;
        }
        if headers_have_unsupported_charset(headers) {
            self.block(SPECULATION_BLOCK.to_string());
            return true;
        }
        let Some(request_id) = params.get("requestId").and_then(Value::as_str) else {
            self.block(SPECULATION_UNREADABLE_BLOCK.to_string());
            return true;
        };
        let body = timeout_at(
            self.deadline,
            client.send_command(
                "Fetch.getResponseBody",
                Some(json!({ "requestId": request_id })),
                Some(session_id),
            ),
        )
        .await;
        let block_reason: Option<&str> = match body {
            Ok(Ok(body)) => match response_body_text(&body) {
                Some(text) if text.len() <= MAX_SPECULATION_SCAN_BYTES => {
                    html_declares_speculation(&text).then_some(SPECULATION_BLOCK)
                }
                // A document that cannot be read, uses a forbidden encoding,
                // or is too large to scan cannot be proven free of speculation.
                _ => Some(SPECULATION_UNREADABLE_BLOCK),
            },
            _ => Some(SPECULATION_UNREADABLE_BLOCK),
        };
        if let Some(reason) = block_reason {
            self.block(reason.to_string());
            return true;
        }
        false
    }

    pub(super) fn guards(&self, session_id: &str) -> bool {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(session_id)
    }

    /// Records a session the browser attached while the join runs. The phase is
    /// read and the session recorded under one lock, so teardown either sees the
    /// session or receives `TearingDown`.
    pub(super) fn adopt(&self, session_id: &str) -> AdoptOutcome {
        let phase = self.phase.lock().unwrap_or_else(|e| e.into_inner());
        match *phase {
            GuardPhase::Active => {
                self.sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(session_id.to_string());
                AdoptOutcome::Active
            }
            GuardPhase::TearingDown => AdoptOutcome::TearingDown,
            GuardPhase::Released => AdoptOutcome::Released,
        }
    }

    /// Whether the tab may request `url`; a refusal is recorded for the join.
    pub(super) async fn admits(&self, url: &str) -> bool {
        match crate::poppy::check_request(url, self.local, self.deadline).await {
            Ok(()) => true,
            Err(e) => {
                self.block(e.message);
                false
            }
        }
    }

    fn block(&self, message: String) {
        let mut blocked = self.blocked.lock().unwrap_or_else(|e| e.into_inner());
        if blocked.is_none() {
            *blocked = Some(message);
        }
    }

    fn blocked(&self) -> Option<String> {
        self.blocked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    async fn check_socket_attempt(&self, api: &str, url: &str, filter: Option<&DomainFilter>) {
        let check = if api == "WebSocket" {
            crate::poppy::check_websocket_request(url, self.local, self.deadline).await
        } else {
            crate::poppy::check_request(url, self.local, self.deadline).await
        };
        if let Err(e) = check {
            self.block(e.message);
            return;
        }
        if let Some(filter) = filter {
            if let Err(message) = filter.check_url(url) {
                self.block(message);
            }
        }
    }

    /// Fails the join if a request was refused, a blocked socket/transport
    /// attempt violated the rules, or a response came from a refused address,
    /// so the join stops before its next step.
    async fn checkpoint(
        &self,
        events: &mut tokio::sync::mpsc::Receiver<super::cdp::types::CdpEvent>,
        filter: Option<&DomainFilter>,
    ) -> Result<(), String> {
        if let Some(message) = self.blocked() {
            return Err(fail("request_blocked", message));
        }
        for _ in 0..GUARD_EVENT_CAPACITY {
            if self.blocked().is_some() || Instant::now() >= self.deadline {
                break;
            }
            let Ok(event) = events.try_recv() else {
                break;
            };
            if !event.session_id.as_deref().is_some_and(|s| self.guards(s)) {
                continue;
            }
            match event.method.as_str() {
                "Network.responseReceived" => {
                    let response = event.params.get("response");
                    let url = response
                        .and_then(|r| r.get("url"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let remote = response
                        .and_then(|r| r.get("remoteIPAddress"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    self.record_remote_address(
                        event.session_id.as_deref().unwrap_or_default(),
                        &event.params,
                    );
                    if let Err(e) = crate::poppy::check_connected_address(url, remote) {
                        self.block(e.message);
                        break;
                    }
                }
                "Runtime.bindingCalled" => {
                    if event.params.get("name").and_then(Value::as_str) != Some(POPPY_NET_BINDING) {
                        continue;
                    }
                    let count = self.binding_events.fetch_add(1, Ordering::Relaxed) + 1;
                    if count > MAX_BINDING_EVENTS {
                        self.block(
                            "The join page exceeded the network guard event limit".to_string(),
                        );
                        break;
                    }
                    let Some(payload) = event.params.get("payload").and_then(Value::as_str) else {
                        self.block("The join page sent an invalid network guard event".to_string());
                        break;
                    };
                    if payload.len() > MAX_BINDING_PAYLOAD_BYTES {
                        self.block(
                            "The join page sent an oversized network guard event".to_string(),
                        );
                        break;
                    }
                    let Ok(parsed) = serde_json::from_str::<Value>(payload) else {
                        self.block("The join page sent an invalid network guard event".to_string());
                        break;
                    };
                    let api = parsed
                        .get("api")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let url = parsed
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    self.check_socket_attempt(api, url, filter).await;
                }
                "Network.webSocketCreated" => {
                    let url = event
                        .params
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    self.check_socket_attempt("WebSocket", url, filter).await;
                }
                _ => {}
            }
        }
        match self.blocked() {
            Some(message) => Err(fail("request_blocked", message)),
            None => Ok(()),
        }
    }
}

fn same_resource(a: &str, b: &str) -> bool {
    match (Url::parse(a), Url::parse(b)) {
        (Ok(mut a), Ok(mut b)) => {
            a.set_fragment(None);
            b.set_fragment(None);
            a == b
        }
        _ => false,
    }
}

fn check_domain(filter: &Option<DomainFilter>, url: &str) -> Result<(), crate::poppy::JoinError> {
    match filter {
        Some(filter) => filter
            .check_url(url)
            .map_err(|message| crate::poppy::JoinError {
                code: "domain_not_allowed",
                message,
            }),
        None => Ok(()),
    }
}

/// Reads the Company's `poppy.json`. The session's domain allowlist is checked
/// on the discovery URL and on every redirect hop before it is requested, and
/// on the endpoint the document names before the browser navigates to it.
async fn discover(
    cmd: &Value,
    state: &DaemonState,
    deadline: Instant,
) -> Result<crate::poppy::Discovery, String> {
    let url = cmd
        .get("url")
        .and_then(Value::as_str)
        .ok_or("Missing 'url' parameter")?;
    let trust = match cmd.get("tls") {
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|e| format!("Invalid TLS options: {e}"))?,
        None => crate::tls::TrustOptions::default(),
    };
    let to_error = |e: crate::poppy::JoinError| fail(e.code, e.message);
    let filter = state.domain_filter.read().await.clone();
    let target = crate::poppy::target(url).map_err(to_error)?;
    let discovery = crate::poppy::fetch(target, deadline, &trust, |hop| {
        check_domain(&filter, hop.as_str())
    })
    .await
    .map_err(to_error)?;
    check_domain(&filter, &discovery.endpoint).map_err(to_error)?;
    Ok(discovery)
}

/// Records a guard removal error unless the session was already gone; a
/// detached session's controls went with it.
fn note_guard_removal_error(errors: &mut Vec<String>, session_id: &str, error: &str) {
    if !super::cdp::client::is_session_detached_error(error) {
        errors.push(format!("{session_id}: {error}"));
    }
}

/// Ends a failed join. The browser is killed and reaped first, and the guard is
/// released and cleared only once that is confirmed. If the kill cannot be
/// confirmed, the guard stays in `TearingDown` so nothing can run unguarded.
async fn finish_failed_join_cleanup(
    state: &mut DaemonState,
    guard: &JoinGuard,
    closed: Result<(), String>,
    result: Result<Value, String>,
) -> Result<Value, String> {
    match closed {
        Ok(()) => {
            let mut slot = state.poppy_guard.write().await;
            guard.release();
            *slot = None;
            drop(slot);
            result
                .map_err(|err| format!("{err}; closed the browser because a join page did not unload"))
        }
        Err(kill_error) => result.map_err(|err| {
            format!(
                "{err}; could not confirm the browser was closed, so the join guard stays in place: {kill_error}"
            )
        }),
    }
}

/// Removes the join's network controls under the controls gate and re-syncs each
/// session's ordinary interception, returning what it could not withdraw.
async fn withdraw_join_controls(state: &DaemonState, guard: &JoinGuard) -> Result<(), String> {
    let client = match state.browser.as_ref() {
        Some(mgr) => mgr.client.clone(),
        None => return Err("Browser not launched".to_string()),
    };
    let withdrawn = timeout(JOIN_CONTROLS_TIMEOUT, async {
        let _gate = guard.controls_gate().await;
        let mut errors = guard.remove_session_guards(&client, true).await;
        for sid in guard.all_sessions() {
            if let Err(error) = super::actions::sync_fetch_interception(state, &sid).await {
                errors.push(format!("Fetch interception on {sid}: {error}"));
            }
        }
        errors
    })
    .await;
    match withdrawn {
        Ok(errors) if errors.is_empty() => Ok(()),
        Ok(errors) => Err(errors.join("; ")),
        Err(_) => Err(format!(
            "timed out after {JOIN_CONTROLS_TIMEOUT:?} removing the join's network controls"
        )),
    }
}

/// Discovery, then steps 1 to 3 of the browser join, with the authorizer between them.
pub(super) async fn handle_join(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
    let field = |name: &str| {
        cmd.get(name)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| format!("Missing '{}' parameter", name))
    };
    let authorizer = field("authorizer")?;
    let cwd = cmd.get("cwd").and_then(Value::as_str);
    let timeout_ms = state.timeout_ms(cmd);

    state
        .refuse_auto_connect()
        .map_err(|e| fail("auto_connect_refused", e))?;
    state
        .require_owned_browser()
        .map_err(|e| fail("browser_not_owned", e))?;
    // One deadline covers discovery, navigation, the authorizer and the submit.
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let discovery = discover(cmd, state, deadline).await?;
    let session_id = state
        .browser
        .as_ref()
        .ok_or("Browser not launched")?
        .active_session_id()?
        .to_string();

    super::actions::ensure_browser_auto_attach(state)
        .await
        .map_err(|e| fail("join_failed", e))?;
    let guard = JoinGuard::new(&session_id, discovery.local, deadline);
    let client = state
        .browser
        .as_ref()
        .ok_or("Browser not launched")?
        .client
        .clone();
    let mut infos = client.subscribe_methods_bounded(
        &[
            "Network.responseReceivedExtraInfo",
            "Network.responseReceived",
            "Runtime.bindingCalled",
        ],
        GUARD_EVENT_CAPACITY,
    );
    let mut events = client.subscribe_methods_bounded(
        &[
            "Network.responseReceived",
            "Runtime.bindingCalled",
            "Network.webSocketCreated",
        ],
        GUARD_EVENT_CAPACITY,
    );
    let filter = state.domain_filter.read().await.clone();
    let recorder = {
        let guard = guard.clone();
        tokio::spawn(async move {
            let mut binding_seen = 0usize;
            while let Some(event) = infos.recv().await {
                let Some(sid) = event.session_id.clone().filter(|s| guard.guards(s)) else {
                    continue;
                };
                match event.method.as_str() {
                    "Network.responseReceivedExtraInfo" => {
                        guard.record_address_space(&sid, &event.params);
                    }
                    "Network.responseReceived" => {
                        // Kept in the background so a missing address-space
                        // report still has the connected address, even when the
                        // checkpoint loop has not run yet.
                        guard.record_remote_address(&sid, &event.params);
                    }
                    "Runtime.bindingCalled" => {
                        if guard.blocked().is_some()
                            || event.params.get("name").and_then(Value::as_str)
                                != Some(POPPY_NET_BINDING)
                        {
                            continue;
                        }
                        binding_seen += 1;
                        if binding_seen > MAX_BINDING_EVENTS {
                            guard.block(
                                "The join page exceeded the network guard event limit".to_string(),
                            );
                            continue;
                        }
                        if event
                            .params
                            .get("payload")
                            .and_then(Value::as_str)
                            .is_some_and(|p| p.len() > MAX_BINDING_PAYLOAD_BYTES)
                        {
                            guard.block(
                                "The join page sent an oversized network guard event".to_string(),
                            );
                        }
                    }
                    _ => {}
                }
            }
        })
    };
    *state.poppy_guard.write().await = Some(guard.clone());
    let setup_result = match super::actions::sync_fetch_interception(state, &session_id).await {
        Err(e) => Err(fail("join_failed", e)),
        Ok(()) => guard
            .install_session_guard(&client, &session_id, false)
            .await
            .map_err(|e| fail("join_failed", e)),
    };
    let result = match setup_result {
        Err(e) => Err(e),
        Ok(()) => {
            let join = run_join(
                state,
                &guard,
                &mut events,
                filter.as_ref(),
                &discovery.endpoint,
                &authorizer,
                &discovery.origin,
                cwd,
                deadline,
            );
            timeout_at(deadline, join).await.unwrap_or_else(|_| {
                Err(fail(
                    "join_failed",
                    format!(
                        "Timed out after {}ms waiting for the join to finish",
                        timeout_ms
                    ),
                ))
            })
        }
    };
    drop(events);
    let result = match guard.blocked() {
        Some(message) => Err(fail("request_blocked", message)),
        None => result,
    };
    let result = result.map_err(|e| guard.redact(e));
    let join_succeeded = result.is_ok();
    let result = if join_succeeded {
        // Release and clear first, so a queued setup sees `Released` instead of
        // installing join controls and the re-sync below drops the join patterns.
        guard.release();
        *state.poppy_guard.write().await = None;
        if let Err(error) = withdraw_join_controls(state, &guard).await {
            eprintln!(
                "Joined the browser but could not remove the join's network controls: {error}"
            );
        }
        result
    } else {
        // A failure after the guard was installed can leave a page or popup that
        // ran without it, so the only safe end is a confirmed browser kill: the
        // whole process tree dies before the guard is cleared.
        guard.begin_teardown().await;
        let closed = super::actions::close_browser_after_failed_join(state).await;
        finish_failed_join_cleanup(state, &guard, closed, result).await
    };
    recorder.abort();
    result
}

#[allow(clippy::too_many_arguments)]
async fn run_join(
    state: &mut DaemonState,
    guard: &JoinGuard,
    events: &mut tokio::sync::mpsc::Receiver<super::cdp::types::CdpEvent>,
    filter: Option<&DomainFilter>,
    endpoint: &str,
    authorizer: &str,
    origin: &str,
    cwd: Option<&str>,
    deadline: Instant,
) -> Result<Value, String> {
    let navigated = super::actions::handle_navigate(&json!({ "url": endpoint }), state).await;
    let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
    let page = mgr.evaluate(READ_CODE, None).await;
    *guard.code.lock().unwrap_or_else(|e| e.into_inner()) = page
        .as_ref()
        .ok()
        .and_then(|p| p.get("code"))
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty())
        .map(str::to_string);
    guard.checkpoint(events, filter).await?;
    navigated.map_err(|e| fail("join_failed", e))?;
    let page = page.map_err(|e| fail("join_failed", e))?;
    let href = page.get("href").and_then(Value::as_str).unwrap_or_default();
    // The code is read only from the endpoint the Company published.
    if !same_resource(href, endpoint) {
        return Err(fail(
            "join_failed",
            "The browser session page is not the endpoint the Company published",
        ));
    }
    let code = page
        .get("code")
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty())
        .map(str::to_string)
        .ok_or_else(|| fail("join_failed", "The browser session page has no code form"))?;
    guard.checkpoint(events, filter).await?;

    let input = json!({
        "code": code,
        "authorize_url": format!("{}/authorize", endpoint.trim_end_matches('/')),
        "origin": origin,
        "poppy_version": "1.0",
    });
    let signed_in = run_authorizer(authorizer, cwd, &input, &code, deadline).await?;
    guard.checkpoint(events, filter).await?;

    // Subscribe before submitting so the navigation cannot be missed.
    let session_id = mgr.active_session_id()?.to_string();
    let mut nav_events = mgr.client.subscribe();
    let submitted = mgr
        .evaluate(SUBMIT, None)
        .await
        .map_err(|e| fail("join_failed", e))?;
    if submitted != json!(true) {
        return Err(fail(
            "join_failed",
            "The page no longer shows the join form",
        ));
    }
    let wait = async {
        loop {
            match nav_events.recv().await {
                Ok(event)
                    if event.session_id.as_deref() == Some(session_id.as_str())
                        && event.method == "Page.frameNavigated"
                        && event.params.pointer("/frame/parentId").is_none() =>
                {
                    return Ok(event
                        .params
                        .pointer("/frame/url")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string());
                }
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    return Err(fail("join_failed", "CDP event stream closed"))
                }
            }
        }
    };
    let url = timeout_at(deadline, wait)
        .await
        .map_err(|_| fail("join_failed", "Timed out waiting for the join to finish"))??;
    guard.checkpoint(events, filter).await?;
    // A Company's error page stays on the endpoint; success leaves it.
    if same_resource(&url, endpoint) {
        return Err(fail(
            "join_failed",
            "The Company did not accept the browser session form",
        ));
    }
    // A target that fails to load commits a browser error page, not a site page.
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err(fail(
            "join_failed",
            "The page the join redirected to did not load",
        ));
    }
    // A redirect the domain filter blocked commits a synthetic error page.
    if let Some(filter) = state.domain_filter.read().await.as_ref() {
        if filter.check_url(&url).is_err() {
            return Err(fail(
                "join_failed",
                "The join redirected to a host outside the allowed domains",
            ));
        }
    }
    let url = url.replace(&code, "[redacted]");
    state.ref_map.invalidate_page(&session_id);
    Ok(json!({ "experimental": true, "joined": true, "signed_in": signed_in, "url": url }))
}

fn shell_command(command: &str) -> Command {
    #[cfg(windows)]
    {
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", command]);
        cmd
    }
    #[cfg(not(windows))]
    {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", command]);
        cmd
    }
}

/// Runs the authorizer with `input` as one JSON line on stdin and returns
/// whether it signed the browser in.
async fn run_authorizer(
    command: &str,
    cwd: Option<&str>,
    input: &Value,
    code: &str,
    deadline: Instant,
) -> Result<bool, String> {
    let failed = |message: String| fail("authorizer_failed", message);
    let mut cmd = shell_command(command);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| failed(format!("Could not start authorizer: {}", e)))?;
    let line = format!("{}\n", input);
    let mut stdin = child.stdin.take();
    let run = async move {
        if let Some(pipe) = stdin.as_mut() {
            // A broken pipe means the authorizer exited unread; its status explains why.
            let _ = pipe.write_all(line.as_bytes()).await;
        }
        drop(stdin);
        child.wait_with_output().await
    };
    let output = timeout_at(deadline, run)
        .await
        .map_err(|_| failed("Authorizer did not finish before the join timed out".to_string()))?
        .map_err(|e| failed(format!("Could not wait for authorizer: {}", e)))?;
    interpret_output(
        output.status.success(),
        &String::from_utf8_lossy(&output.stdout),
        code,
    )
}

/// `{"signed_in": bool}` with exit 0, or `{"error": "<code>"}` with a nonzero exit.
fn interpret_output(success: bool, stdout: &str, code: &str) -> Result<bool, String> {
    let parsed: Option<Value> = stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .and_then(|line| serde_json::from_str(line.trim()).ok());
    if !success {
        let error = parsed
            .as_ref()
            .and_then(|v| v.get("error"))
            .and_then(Value::as_str)
            .filter(|e| !e.is_empty() && !e.contains(code));
        return Err(match error {
            Some(error) => fail(error, "The authorizer reported an error"),
            None => fail(
                "authorizer_failed",
                "The authorizer failed without an error code",
            ),
        });
    }
    parsed
        .as_ref()
        .and_then(|v| v.get("signed_in"))
        .and_then(Value::as_bool)
        .ok_or_else(|| {
            fail(
                "authorizer_failed",
                "The authorizer exited 0 without a JSON line containing signed_in",
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn in_ms(ms: u64) -> Instant {
        Instant::now() + Duration::from_millis(ms)
    }

    #[test]
    fn authorizer_output_is_interpreted() {
        assert_eq!(
            interpret_output(true, "{\"signed_in\":true}\n", "bc_1"),
            Ok(true)
        );
        assert_eq!(
            interpret_output(true, "noise\n{\"signed_in\":false}", "bc_1"),
            Ok(false)
        );
        assert_eq!(
            interpret_output(false, "{\"error\":\"insufficient_scope\"}", "bc_1").unwrap_err(),
            "poppy:insufficient_scope: The authorizer reported an error"
        );
    }

    #[test]
    fn malformed_authorizer_output_is_authorizer_failed() {
        for (success, stdout) in [
            (true, ""),
            (true, "{\"signed_in\":\"yes\"}"),
            (false, ""),
            (false, "not json"),
            (false, "{\"error\":\"\"}"),
            (false, "{\"error\":\"leak_bc_1\"}"),
        ] {
            let err = interpret_output(success, stdout, "bc_1").unwrap_err();
            assert!(
                err.starts_with("poppy:authorizer_failed: "),
                "{stdout}: {err}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_authorizer_gets_one_json_line_in_its_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("marker"), "").unwrap();
        let script = "read line; case \"$line\" in *bc_1*) [ -f marker ] && \
                      echo '{\"signed_in\":true}' || echo '{\"signed_in\":false}';; esac";
        let cwd = dir.path().to_str().unwrap();
        let input = json!({ "code": "bc_1" });
        assert_eq!(
            run_authorizer(script, Some(cwd), &input, "bc_1", in_ms(5_000)).await,
            Ok(true)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_slow_authorizer_is_stopped_at_the_timeout() {
        let started = std::time::Instant::now();
        let err = run_authorizer("sleep 5", None, &json!({}), "bc_1", in_ms(100))
            .await
            .unwrap_err();
        assert!(
            err.contains("did not finish before the join timed out"),
            "{err}"
        );
        assert!(started.elapsed() >= Duration::from_millis(100));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn same_resource_ignores_fragments() {
        assert!(same_resource("http://h/a#x", "http://h/a"));
        assert!(!same_resource("http://h/", "http://h/a"));
    }

    #[test]
    fn speculation_headers_and_markup_are_recognized() {
        let headers = |name: &str, value: &str| json!([{ "name": name, "value": value }]);
        for value in ["/rules.json", "\"/rules.json\""] {
            assert!(headers_start_speculation(Some(&headers(
                "Speculation-Rules",
                value
            ))));
        }
        assert!(headers_start_speculation(Some(&headers(
            "speculation-rules",
            "x"
        ))));
        assert!(headers_start_speculation(Some(&headers(
            "Link",
            "</a>; rel=prefetch"
        ))));
        assert!(headers_start_speculation(Some(&headers(
            "link",
            "</a>; rel=\"prerender\""
        ))));
        assert!(headers_start_speculation(Some(&headers(
            "Link",
            "<https://a>; rel=prefetch; as=document"
        ))));
        assert!(!headers_start_speculation(Some(&headers(
            "Link",
            "</a>; rel=preload"
        ))));
        assert!(!headers_start_speculation(Some(&headers(
            "Content-Type",
            "text/html"
        ))));
        assert!(!headers_start_speculation(None));

        assert!(html_declares_speculation(
            r#"<script type="speculationrules">{"prefetch":[]}</script>"#
        ));
        assert!(html_declares_speculation("<SCRIPT TYPE=speculationrules>"));
        assert!(html_declares_speculation(
            r#"<link rel="prefetch" href="/x">"#
        ));
        assert!(html_declares_speculation(
            r#"<link rel="alternate prerender" href="/x">"#
        ));
        assert!(!html_declares_speculation(
            r#"<link rel="stylesheet" href="/x">"#
        ));
        assert!(!html_declares_speculation(
            r#"<script src="/app.js"></script>"#
        ));
        assert!(!html_declares_speculation(
            r#"<p>type="speculationrules" rel="prefetch"</p>"#
        ));
    }

    #[test]
    fn a_link_uri_is_not_a_relation_and_entities_do_not_hide_one() {
        // A `rel=prefetch` inside the URI is not a link relation.
        assert!(!link_rel_speculates(
            r#"<https://example.com/?rel=prefetch>; rel="canonical""#
        ));
        assert!(!link_rel_speculates(
            "</https://example.com/?rel=prefetch>; rel=stylesheet"
        ));
        // The relation after the URI is.
        assert!(link_rel_speculates(
            r#"<https://example.com/a>; rel="prefetch""#
        ));
        assert!(link_rel_speculates(
            r#"<https://example.com/?rel=canonical>; rel="prefetch", </b>; rel=alternate"#
        ));
        assert!(!link_rel_speculates(
            r#"<https://example.com/a>; rel="dns-prefetch""#
        ));

        // Character references cannot hide a rule or a relation.
        assert!(html_declares_speculation(
            r#"<script type="&#115;peculationrules">"#
        ));
        assert!(html_declares_speculation(
            r#"<script type="&#x73;peculationrules">"#
        ));
        assert!(html_declares_speculation(
            r#"<script data-x="&quot;>" type="&#x73;peculationrules">"#
        ));
        assert!(html_declares_speculation(
            r#"<link rel="&#112;refetch" href="/x">"#
        ));
        assert!(html_declares_speculation(
            "<link rel=pre&#102;etch href=/x>"
        ));
        assert!(html_declares_speculation(
            r#"<link rel="alternate&#32;prerender" href="/x">"#
        ));
        assert!(!html_declares_speculation(
            r#"<link rel="&#115;tylesheet" href="/x">"#
        ));
    }

    #[tokio::test]
    async fn a_public_join_refuses_a_response_from_a_non_public_address() {
        let guard = JoinGuard::new("s1", false, in_ms(5_000));
        guard.record_remote_address(
            "s1",
            &json!({ "requestId": "n1", "response": { "remoteIPAddress": "127.0.0.1" } }),
        );
        // No address-space report arrives, so the connected address decides.
        assert!(!guard.admits_response("s1", "n1", Some(200)).await);
        assert!(guard.blocked().is_some());

        let guard = JoinGuard::new("s2", false, in_ms(5_000));
        guard.record_remote_address(
            "s2",
            &json!({ "requestId": "n2", "response": { "remoteIPAddress": "93.184.216.34" } }),
        );
        assert!(guard.admits_response("s2", "n2", Some(200)).await);
        assert!(guard.blocked().is_none());

        // Another session's evidence never answers for this one.
        let guard = JoinGuard::new("s3", false, in_ms(5_000));
        guard.record_remote_address(
            "other",
            &json!({ "requestId": "n3", "response": { "remoteIPAddress": "127.0.0.1" } }),
        );
        assert!(guard.admits_response("s3", "n3", Some(200)).await);
    }

    #[test]
    fn an_error_page_document_is_scanned_and_a_bodyless_one_is_not() {
        let document = |status: i64| {
            json!({
                "resourceType": "Document",
                "responseStatusCode": status,
                "responseHeaders": [{ "name": "Content-Type", "value": "text/html" }],
            })
        };
        for status in [200, 300, 302, 404, 500] {
            assert!(
                document_body_is_scannable(&document(status)),
                "a {status} page without a Location redirect carries markup"
            );
        }
        for status in [101, 204, 205, 304] {
            assert!(
                !document_body_is_scannable(&document(status)),
                "a {status} response has no body to read"
            );
        }
        for status in [301, 302, 303, 307, 308] {
            assert!(
                !document_body_is_scannable(&json!({
                    "resourceType": "Document",
                    "responseStatusCode": status,
                    "responseHeaders": [
                        { "name": "Content-Type", "value": "text/html" },
                        { "name": "Location", "value": "/next" }
                    ],
                })),
                "a {status} redirect with Location has no renderable body"
            );
        }
        assert!(!document_body_is_scannable(&json!({
            "resourceType": "Document",
            "responseStatusCode": 200,
            "responseErrorReason": "ConnectionReset",
        })));

        // A page with no usable content type is still scanned.
        assert!(document_body_is_scannable(&json!({
            "resourceType": "Document",
            "responseStatusCode": 404,
        })));
    }

    #[test]
    fn response_bodies_are_read_plain_or_base64() {
        assert_eq!(
            response_body_text(&json!({ "body": "<html>", "base64Encoded": false })).as_deref(),
            Some("<html>")
        );
        assert_eq!(
            response_body_text(&json!({ "body": "PGh0bWw+", "base64Encoded": true })).as_deref(),
            Some("<html>")
        );
        assert_eq!(
            response_body_text(&json!({ "body": "!!!", "base64Encoded": true })),
            None
        );
    }

    #[tokio::test]
    async fn checkpoint_stops_at_first_block_and_bounds_binding_flood() {
        let guard = JoinGuard::new("s1", false, in_ms(5_000));
        let (tx, mut rx) = tokio::sync::mpsc::channel(GUARD_EVENT_CAPACITY);
        for i in 0..GUARD_EVENT_CAPACITY {
            tx.try_send(super::super::cdp::types::CdpEvent {
                method: "Runtime.bindingCalled".to_string(),
                params: json!({
                    "name": POPPY_NET_BINDING,
                    "payload": json!({
                        "api": "WebSocket",
                        "url": format!("ws://127.0.0.1:{}/ws", 8000 + i),
                    })
                    .to_string(),
                }),
                session_id: Some("s1".to_string()),
            })
            .unwrap();
        }
        let err = guard.checkpoint(&mut rx, None).await.unwrap_err();
        assert!(err.starts_with("poppy:request_blocked: "), "{err}");
        assert_eq!(guard.binding_events.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn checkpoint_blocks_excessive_and_oversized_binding_events() {
        let guard = JoinGuard::new("s1", false, in_ms(5_000));
        let (tx, mut rx) = tokio::sync::mpsc::channel(GUARD_EVENT_CAPACITY);
        for _ in 0..=MAX_BINDING_EVENTS {
            tx.try_send(super::super::cdp::types::CdpEvent {
                method: "Runtime.bindingCalled".to_string(),
                params: json!({
                    "name": POPPY_NET_BINDING,
                    "payload": json!({
                        "api": "WebSocket",
                        "url": "wss://93.184.216.34/ws",
                    })
                    .to_string(),
                }),
                session_id: Some("s1".to_string()),
            })
            .unwrap();
        }
        let err = guard.checkpoint(&mut rx, None).await.unwrap_err();
        assert!(
            err.contains("exceeded the network guard event limit"),
            "{err}"
        );

        let guard = JoinGuard::new("s1", false, in_ms(5_000));
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        tx.try_send(super::super::cdp::types::CdpEvent {
            method: "Runtime.bindingCalled".to_string(),
            params: json!({
                "name": POPPY_NET_BINDING,
                "payload": "x".repeat(MAX_BINDING_PAYLOAD_BYTES + 1),
            }),
            session_id: Some("s1".to_string()),
        })
        .unwrap();
        let err = guard.checkpoint(&mut rx, None).await.unwrap_err();
        assert!(err.contains("oversized network guard event"), "{err}");
    }

    /// Fake CDP endpoint that accepts one connection and answers every command.
    async fn spawn_idle_cdp_server() -> String {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                return;
            };
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let Ok(command) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                let reply = json!({ "id": command["id"], "result": {} });
                if ws.send(Message::Text(reply.to_string())).await.is_err() {
                    return;
                }
            }
        });
        url
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_confirmed_kill_clears_the_guard_after_a_failed_join() {
        let url = spawn_idle_cdp_server().await;
        let client = super::super::cdp::client::CdpClient::connect(&url)
            .await
            .unwrap();
        let child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let pid = child.id();
        let mut state = DaemonState::new();
        state.browser = Some(
            super::super::browser::BrowserManager::for_test_with_process(
                client,
                url,
                super::super::browser::BrowserProcess::Chrome(
                    super::super::cdp::chrome::ChromeProcess::for_test(child),
                ),
            ),
        );
        let guard = JoinGuard::for_test("s1");
        *state.poppy_guard.write().await = Some(guard.clone());

        guard.begin_teardown().await;
        let closed = super::super::actions::close_browser_after_failed_join(&mut state).await;
        let err = finish_failed_join_cleanup(
            &mut state,
            &guard,
            closed,
            Err(fail("join_failed", "boom")),
        )
        .await
        .unwrap_err();

        assert!(
            !process_is_alive(pid),
            "the browser must be dead and reaped"
        );
        assert!(state.browser.is_none());
        assert!(
            state.poppy_guard.read().await.is_none(),
            "the guard clears once the kill is confirmed"
        );
        assert_eq!(guard.phase(), GuardPhase::Released);
        assert!(
            err.contains("closed the browser because a join page did not unload"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn an_unconfirmed_kill_keeps_the_guard_in_teardown() {
        let mut state = DaemonState::new();
        let guard = JoinGuard::for_test("s1");
        *state.poppy_guard.write().await = Some(guard.clone());
        guard.begin_teardown().await;

        let err = finish_failed_join_cleanup(
            &mut state,
            &guard,
            Err("the process would not die".to_string()),
            Err(fail("join_failed", "boom")),
        )
        .await
        .unwrap_err();

        assert_eq!(guard.phase(), GuardPhase::TearingDown);
        assert!(
            state.poppy_guard.read().await.is_some(),
            "the guard stays while the process is not confirmed dead"
        );
        assert!(err.contains("the process would not die"), "{err}");
    }

    #[test]
    fn long_quoted_and_commented_speculation_tags_are_tokenized_cleanly() {
        let padding = "a".repeat(2048);
        let long_tag =
            format!("<script data-pad=\"{padding}\" type=\"speculationrules\">{{}}</script>");
        assert!(html_declares_speculation(&long_tag));
        assert!(html_declares_speculation(
            r#"<script data-x=">" type="speculationrules">{}</script>"#
        ));
        assert!(html_declares_speculation(
            r#"<script data-x="&quot;>" type="speculationrules">{}</script>"#
        ));
        assert!(html_declares_speculation(
            r#"<script data-x='type="text/javascript"' type="speculationrules">{}</script>"#
        ));
        assert!(html_declares_speculation(
            r#"<script/type="&#115;peculationrules">{}</script>"#
        ));
        // Semicolon-less numeric refs, leading zeros, and named whitespace entities.
        assert!(html_declares_speculation(
            r#"<script type="&#115&#112&#101&#99&#117&#108&#97&#116&#105&#111&#110&#114&#117&#108&#101&#115">{}</script>"#
        ));
        assert!(html_declares_speculation(
            r#"<script type="&#x73peculationrules">{}</script>"#
        ));
        assert!(html_declares_speculation(
            r#"<script type="&#00000000000000000000115peculationrules">{}</script>"#
        ));
        assert!(html_declares_speculation(
            r#"<link rel="alternate&Tab;prefetch" href="http://127.0.0.1/">"#
        ));
        assert!(html_declares_speculation(
            r#"<link rel="alternate&NewLine;prerender" href="http://127.0.0.1/">"#
        ));
        // Comments are not skipped so HTML5 abrupt comment closings cannot smuggle tags.
        assert!(html_declares_speculation(
            r#"<!--><script type="speculationrules">{}</script>"#
        ));
        assert!(html_declares_speculation(
            r#"<!---><script type="speculationrules">{}</script>"#
        ));
        assert!(html_declares_speculation(
            r#"<!-- x --!><script type="speculationrules">{}</script>"#
        ));
        assert!(html_declares_speculation(
            r#"<!-- <script type="speculationrules">{}</script> --><p>ok</p>"#
        ));
        assert!(html_declares_speculation(
            r#"<!-- comment --><link data-a=">" rel="&#112;refetch" href="http://127.0.0.1/">"#
        ));
        // Fake tag fragments with unclosed quotes inside comments, rawtext, or
        // other attributes must never swallow a following real tag.
        assert!(html_declares_speculation(
            r#"<!-- <script x=" --><script type="speculationrules">{}</script>"#
        ));
        assert!(html_declares_speculation(
            r#"<textarea><script x="</textarea><script type="speculationrules">{}</script>"#
        ));
        assert!(html_declares_speculation(
            r#"<script>var s = "<script x=\"";</script><script type="speculationrules">{}</script>"#
        ));
        assert!(html_declares_speculation(
            r#"<div data-x='<script x="'></div><script type="speculationrules">{}</script>"#
        ));
        // Foreign SVG/MathML self-closing elements and CDATA blocks do not enter
        // HTML rawtext, so a following script with a quoted `>` is still caught.
        assert!(html_declares_speculation(
            r#"<svg><title/><script data-x=">" type="speculationrules">{}</script></svg>"#
        ));
        assert!(html_declares_speculation(
            r#"<svg><script/><script data-x=">" type="speculationrules">{}</script></svg>"#
        ));
        assert!(html_declares_speculation(
            r#"<svg><![CDATA[<script x="]]><script data-x=">" type="speculationrules">{}</script></svg>"#
        ));
        // Linear-time behavior on repeated comments and stray `<` characters.
        let many_comments = format!("{}<p>ok</p>", "<!-- c -->".repeat(5000));
        assert!(!html_declares_speculation(&many_comments));
        let many_lt = "<".repeat(50_000);
        assert!(!html_declares_speculation(&many_lt));
        // Unexpected leading `=` starts an attribute name per HTML5 §13.2.5.32.
        assert!(html_declares_speculation(
            r#"<script = type="speculationrules">{}</script>"#
        ));
        assert!(html_declares_speculation(
            r#"<link = rel="prefetch" href="http://127.0.0.1/">"#
        ));
        assert!(html_declares_speculation(r#"<meta = charset="utf-16">"#));
        // Unsupported document charsets (header, quoted MIME params, meta content
        // starting directly with `charset=`, duplicate meta content, BOM, or NUL
        // bytes) fail closed.
        assert!(html_declares_speculation(r#"<meta charset="utf-16">"#));
        assert!(html_declares_speculation(
            r#"<meta http-equiv="content-type" content="charset=utf-16">"#
        ));
        assert!(html_declares_speculation(
            r#"<meta http-equiv="content-type" content="text/html; charset=iso-2022-jp">"#
        ));
        assert!(html_declares_speculation(
            r#"<meta http-equiv="content-type" content="text/html; charset=utf-16" content="text/html; charset=utf-8">"#
        ));
        assert!(!html_declares_speculation(
            r#"<meta charset="utf-8"><p>ok</p>"#
        ));
        assert!(headers_have_unsupported_charset(Some(&json!([
            {"name": "Content-Type", "value": "text/html; charset=utf-16le"}
        ]))));
        assert!(headers_have_unsupported_charset(Some(&json!([
            {"name": "Content-Type", "value": "text/html; foo=\"a; charset=utf-8\"; charset=utf-16"}
        ]))));
        assert!(headers_have_unsupported_charset(Some(&json!([
            {"name": "Content-Type", "value": "text/html; charset=utf-8; charset=utf-16"}
        ]))));
        assert!(!headers_have_unsupported_charset(Some(&json!([
            {"name": "Content-Type", "value": "text/html; foo=\"a; charset=utf-16\"; charset=utf-8"}
        ]))));
        assert!(!headers_have_unsupported_charset(Some(&json!([
            {"name": "Content-Type", "value": "text/html; charset=utf-8"}
        ]))));
        use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
        let utf16_le = BASE64.encode(b"\xFF\xFE<\x00p\x00>\x00");
        assert!(response_body_text(&json!({
            "body": utf16_le,
            "base64Encoded": true
        }))
        .is_none());
        let with_nul = BASE64.encode(b"<p>\x00</p>");
        assert!(response_body_text(&json!({
            "body": with_nul,
            "base64Encoded": true
        }))
        .is_none());
        let utf8_bom = BASE64.encode(b"\xEF\xBB\xBF<p>ok</p>");
        assert_eq!(
            response_body_text(&json!({
                "body": utf8_bom,
                "base64Encoded": true
            }))
            .as_deref(),
            Some("<p>ok</p>")
        );
    }

    #[cfg(unix)]
    fn process_is_alive(pid: u32) -> bool {
        // Signal 0 only checks for the process; once it is killed and reaped the
        // call fails.
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }
}
