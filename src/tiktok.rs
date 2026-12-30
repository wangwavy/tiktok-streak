use crate::cdp::BrowserSession;
use crate::config::{Target, is_valid_numeric_id};
use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use tokio::time::sleep;

#[derive(Debug, Deserialize)]
pub struct ConversationRow {
    pub cid: String,
    pub nick: String,
    pub is_group: bool,
}

#[derive(Debug, Deserialize)]
pub struct ResolvedUser {
    pub uid: Option<String>,
    pub unique_id: Option<String>,
    pub nickname: Option<String>,
}

/// A message sent earlier today that never got confirmed. The next run looks for it in the chat
/// before it sends anything, so an unconfirmed send is never repeated blindly.
#[derive(Debug, Clone, Serialize)]
pub struct Recheck {
    pub message: String,
    /// IDs of the last messages that were in the chat right before that send.
    pub anchors: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct BatchTargetSpec {
    pub idx: usize,
    pub cid: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recheck: Option<Recheck>,
}

#[derive(Debug, Deserialize)]
pub struct BatchItemResult {
    pub idx: usize,
    /// "ok" | "not_in_sidebar" | "auth_required" | "failed" (not sent, safe to retry)
    /// | "unconfirmed" (send was clicked but never confirmed, must not be resent blindly)
    pub status: String,
    pub header: String,
    pub error: String,
    pub dispatch_ms: u64,
    pub verify_ms: u64,
}

#[derive(Debug, Deserialize)]
pub struct BatchRunResponse {
    pub results: Vec<BatchItemResult>,
    pub dispatch_total_ms: u64,
    pub settle_ms: u64,
    pub verify_total_ms: u64,
    /// Login or CAPTCHA page showed up, so nothing else can be sent in this run.
    #[serde(default)]
    pub auth_blocked: bool,
}

#[derive(Debug, Deserialize)]
struct SendingEvent {
    idx: usize,
    anchors: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct BatchProgress {
    #[serde(default)]
    lost: bool,
    #[serde(default)]
    sending: Vec<SendingEvent>,
    done: Option<BatchRunResponse>,
    error: Option<String>,
}

#[derive(Debug)]
pub struct DispatchOutcome {
    pub submitted: bool,
    pub error: Option<String>,
    pub auth_required: bool,
}

#[derive(Debug)]
pub struct VerifyOutcome {
    pub verified: bool,
    /// TikTok itself showed the message as failed, so it never reached the friend.
    pub rejected: bool,
    pub error: Option<String>,
}

pub fn validate_tiktok_handle(raw: &str) -> Result<String> {
    let cleaned = raw.trim().trim_start_matches('@');
    if cleaned.len() < 2 || cleaned.len() > 24 {
        return Err(anyhow!(
            "Invalid TikTok handle {raw:?}: must be 2-24 characters"
        ));
    }
    if !cleaned
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
        || cleaned.bytes().all(|b| b == b'.')
    {
        return Err(anyhow!(
            "Invalid TikTok handle {raw:?}: only letters, digits, '_' and '.' are allowed"
        ));
    }
    Ok(cleaned.to_string())
}

pub fn is_login_url(url: &str) -> bool {
    url.to_ascii_lowercase().contains("tiktok.com/login")
}

fn is_transient_nav_error(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}").to_ascii_lowercase();
    msg.contains("execution context was destroyed")
        || msg.contains("cannot find context")
        || msg.contains("inspected target navigated")
}

const EARLIER_SEND_UNKNOWN: &str = "could not tell from the chat, so it was not sent again. Look yourself and use `run --force --only <name>` if it is missing";

/// Event-driven inbox readiness waiter using a single CDP evaluation + MutationObserver
/// (eliminates dozens of sequential 35ms polling RTTs while waking on the exact hydration tick).
const INBOX_READY_OBSERVER_JS: &str = r#"(async () => {
    const isVis = (el) => {
        if (!el) return false;
        const r = el.getBoundingClientRect();
        if (!r || r.width <= 0 || r.height <= 0) return false;
        const s = getComputedStyle(el);
        return s.display !== 'none' && s.visibility !== 'hidden' && s.opacity !== '0';
    };
    let emptySince = 0;
    const check = () => {
        const href = window.location.href || '';
        if (href.toLowerCase().includes('tiktok.com/login')) {
            return { href, captcha: false, count: 0, emptyInbox: false };
        }
        if (!href.toLowerCase().includes('tiktok.com/messages')) {
            return null;
        }
        for (const n of document.querySelectorAll('[id*="captcha"], [class*="captcha-verify"], #captcha_container, [data-e2e*="captcha"]')) {
            if (isVis(n)) return { href, captcha: true, count: 0, emptyInbox: false };
        }
        for (const d of document.querySelectorAll('[role="dialog"], [class*="Captcha"], [class*="VerifyModal"]')) {
            if (!isVis(d)) continue;
            const t = (d.textContent || '').toLowerCase();
            if (t.includes('verify to continue') || t.includes('drag the slider to fit the puzzle')) {
                return { href, captcha: true, count: 0, emptyInbox: false };
            }
        }
        const rows = document.querySelectorAll('[data-conversation-id], [data-e2e="dm-new-conversation-item"]');
        let hydrated = 0;
        for (const r of rows) {
            if ((r.textContent || '').trim().length > 0) hydrated++;
        }
        if (hydrated > 0) return { href, captcha: false, count: hydrated, emptyInbox: false };
        const listEl = document.querySelector('[data-e2e="dm-new-conversation-list"]');
        const looksEmpty = !!listEl && (listEl.textContent || '').toLowerCase().includes('no messages yet');
        if (looksEmpty) {
            if (!emptySince) emptySince = performance.now();
            if (performance.now() - emptySince >= 1500) {
                return { href, captcha: false, count: 0, emptyInbox: true };
            }
        } else {
            emptySince = 0;
        }
        return null;
    };
    const immediate = check();
    if (immediate) return immediate;
    return await new Promise((resolve) => {
        let done = false;
        let obs = null;
        let tick = null;
        let timer = null;
        const finish = (v) => {
            if (done) return;
            done = true;
            if (obs) obs.disconnect();
            if (tick) clearInterval(tick);
            if (timer) clearTimeout(timer);
            resolve(v);
        };
        const probe = () => {
            try {
                const v = check();
                if (v) finish(v);
            } catch (_) {}
        };
        const root = document.documentElement || document.body;
        if (root) {
            obs = new MutationObserver(probe);
            obs.observe(root, { childList: true, subtree: true, characterData: true });
        }
        tick = setInterval(probe, 200);
        timer = setTimeout(() => finish(check() || { href: window.location.href || '', captcha: false, count: 0, emptyInbox: false, timedOut: true }), __INBOX_TIMEOUT_MS__);
    });
})()"#;

/// Shared JS helpers used once per batch/fallback evaluation (zero per-tick re-parsing).
const SHARED_DOM_HELPERS: &str = r#"
const sleep = (ms) => new Promise(r => setTimeout(r, ms));
const norm = (s) => (s || '').replace(/\r\n/g, '\n').replace(/[\u200B-\u200D\uFEFF]/g, '').trim();
const readEditorText = (ed, multiline) => norm(ed ? ((multiline ? ed.innerText : ed.textContent) || ed.textContent || '') : '');
const readItemText = (el, multiline) => norm(el ? ((multiline ? el.innerText : el.textContent) || '') : '');

const isVisible = (el) => {
    if (!el) return false;
    const rect = el.getBoundingClientRect();
    if (!rect || rect.width <= 0 || rect.height <= 0) return false;
    const st = getComputedStyle(el);
    return st.display !== 'none' && st.visibility !== 'hidden' && st.opacity !== '0';
};

const hasVisibleCaptcha = () => {
    for (const n of document.querySelectorAll('[id*="captcha"], [class*="captcha-verify"], #captcha_container, [data-e2e*="captcha"]')) {
        if (isVisible(n)) return true;
    }
    for (const d of document.querySelectorAll('[role="dialog"], [class*="Captcha"], [class*="VerifyModal"]')) {
        if (!isVisible(d)) continue;
        const txt = (d.textContent || '').toLowerCase();
        if (txt.includes('verify to continue') || txt.includes('drag the slider to fit the puzzle')) {
            return true;
        }
    }
    return false;
};

const findScroller = () => {
    const firstRow = document.querySelector('[data-e2e="dm-new-conversation-item"], [data-conversation-id]');
    let cur = firstRow ? firstRow.parentElement : null;
    let overflowFallback = null;
    while (cur && cur !== document.body) {
        const oy = getComputedStyle(cur).overflowY;
        const scrollable = oy === 'auto' || oy === 'scroll' || oy === 'overlay';
        if (scrollable && cur.scrollHeight > cur.clientHeight + 10) return cur;
        if (scrollable && !overflowFallback) overflowFallback = cur;
        cur = cur.parentElement;
    }
    return overflowFallback || document.querySelector('[data-e2e="dm-new-conversation-list"]');
};

const checkPrivacyBlock = () => {
    const phrases = [
        'you can only send messages to friends',
        "due to this user's privacy settings",
        'cannot send messages to this user',
        "you can't send messages",
        'cannot send more messages'
    ];
    const bottom = document.querySelector('[data-e2e="dm-new-chat-bottom"], [data-e2e="message-input-area"]');
    if (bottom) {
        const txt = (bottom.innerText || '').toLowerCase();
        const hit = phrases.find(p => txt.includes(p));
        if (hit) return hit;
    }
    const notices = document.querySelectorAll('[data-e2e="dm-warning"], [data-e2e*="privacy"], [class*="Privacy"], [class*="CannotSend"]');
    for (const n of notices) {
        if (n.closest('[data-e2e="dm-new-chat-item"]')) continue;
        const txt = (n.innerText || '').toLowerCase();
        const hit = phrases.find(p => txt.includes(p));
        if (hit) return hit;
    }
    return '';
};

const waitUntil = (root, predicate, timeoutMs) => new Promise((resolve) => {
    let done = false;
    let obs = null;
    let timer = null;
    const finish = (val) => {
        if (done) return;
        done = true;
        if (obs) obs.disconnect();
        if (timer) clearTimeout(timer);
        resolve(val);
    };
    const safeCheck = () => {
        try { return predicate(); } catch (_) { return null; }
    };
    const immediate = safeCheck();
    if (immediate) return finish(immediate);
    timer = setTimeout(() => finish(safeCheck()), timeoutMs);
    const observeRoot = root || document.body || document.documentElement;
    if (!observeRoot) return finish(null);
    obs = new MutationObserver(() => {
        const v = safeCheck();
        if (v) finish(v);
    });
    obs.observe(observeRoot, {
        childList: true,
        subtree: true,
        characterData: true,
        attributes: true,
        attributeFilter: ['disabled', 'aria-disabled', 'class', 'style', 'hidden', 'contenteditable', 'aria-selected', 'data-e2e', 'data-conversation-id', 'data-message-id']
    });
});

const readHeader = () => {
    const uid = document.querySelector('[data-e2e="chat-uniqueid"]')?.textContent?.trim() || '';
    const nick = document.querySelector('[data-e2e="dm-new-chat-nickname"]')?.textContent?.trim() || '';
    return `${nick}|${uid}`;
};

const findEditor = () =>
    document.querySelector('[data-e2e="message-input-area"] [contenteditable="true"]') ||
    document.querySelector('[class*="DraftEditor-editorContainer"] [contenteditable="true"]') ||
    document.querySelector('div[contenteditable="true"][role="textbox"]') ||
    document.querySelector('div[contenteditable="true"]');

const findMsgList = () =>
    document.querySelector('[data-e2e="dm-new-message-list"]') ||
    document.querySelector('[data-e2e="message-list"]');

// Extracts a stable per-message identity key from DOM attributes or React fiber.
// Live TikTok Web renders no `data-message-id` attribute and stores the persistent message UUID
// on the React fiber around depth 7-10 (`memoizedProps.clientId` / `fiber.key`).
const getItemKey = (el) => {
    if (!el) return '';
    const domId = el.getAttribute('data-message-id') || el.getAttribute('data-msg-id') || el.id;
    if (domId) return `dom:${domId}`;
    const fk = Object.keys(el).find(k => k.startsWith('__reactFiber$') || k.startsWith('__reactInternalInstance$'));
    if (fk) {
        let cur = el[fk];
        let fallbackKey = '';
        for (let d = 0; d < 14 && cur; d++) {
            const p = cur.memoizedProps;
            if (p && typeof p === 'object') {
                for (const pid of [p.clientId, p.serverId, p.messageId, p.msgId]) {
                    if (typeof pid === 'string' && pid.length > 0) return `rk:${pid}`;
                    if (typeof pid === 'number' && Number.isFinite(pid)) return `rk:${pid}`;
                }
            }
            // Higher up, a plain key may belong to a container that all messages share
            if (d < 6 && !fallbackKey && cur.key !== null && cur.key !== undefined && String(cur.key).length > 0) {
                fallbackKey = `rk:${cur.key}`;
            }
            cur = cur.return;
        }
        if (fallbackKey) return fallbackKey;
    }
    return '';
};

const isKeyUniqueIn = (items, key) => {
    if (!key) return false;
    let seen = 0;
    for (let i = items.length - 1; i >= 0; i--) {
        if (getItemKey(items[i]) === key) {
            seen++;
            if (seen > 1) return false;
        }
    }
    return seen === 1;
};

const readBaseline = () => {
    const list = findMsgList();
    const items = list ? [...list.querySelectorAll('[data-e2e="dm-new-chat-item"]')] : [];
    const first = items.length > 0 ? items[0] : null;
    const last = items.length > 0 ? items[items.length - 1] : null;
    // Single O(N) pass to compute per-key frequencies instead of repeated linear scans.
    const counts = new Map();
    const itemKeys = items.map((item) => {
        const k = getItemKey(item);
        if (k) counts.set(k, (counts.get(k) || 0) + 1);
        return k;
    });
    // Unbroken up to the newest message. With a gap at the end, yesterday's message would sit after
    // the last known one and look like today's.
    const lastKeys = [];
    for (let i = itemKeys.length - 1; i >= Math.max(0, itemKeys.length - 3); i--) {
        const k = itemKeys[i];
        if (!k || counts.get(k) !== 1) break;
        lastKeys.unshift(k);
    }
    const lastKey = lastKeys.length > 0 ? lastKeys[lastKeys.length - 1] : '';
    const firstKey = itemKeys.length > 0 && itemKeys[0] && counts.get(itemKeys[0]) === 1 ? itemKeys[0] : '';
    return {
        count: items.length,
        lastKey,
        lastKeys,
        firstKey,
        firstSig: first ? norm(first.textContent).slice(0, 80) : '',
        sig: last ? norm(last.textContent).slice(0, 80) : ''
    };
};

const getNewItemsSince = (list, baseline) => {
    const items = [...list.querySelectorAll('[data-e2e="dm-new-chat-item"]')];
    if (items.length === 0) return [];
    // Nothing was loaded when the baseline was read, so with several messages here now there is no
    // telling the new one from old history (yesterday's identical emoji would match).
    if (baseline.count === 0) return items.length === 1 ? items : [];
    const anchorKeys = baseline.lastKeys && baseline.lastKeys.length > 0
        ? baseline.lastKeys
        : (baseline.lastKey ? [baseline.lastKey] : []);
    for (let k = anchorKeys.length - 1; k >= 0; k--) {
        const anchor = anchorKeys[k];
        for (let i = items.length - 1; i >= 0; i--) {
            if (getItemKey(items[i]) === anchor) {
                // Skip the messages that already followed this one in the baseline
                return items.slice(i + anchorKeys.length - k);
            }
        }
    }
    if (items.length > baseline.count) {
        // Guard against lazy-loaded older history prepended at index 0 shifting old items past baseline.count.
        const headSame = baseline.firstKey
            ? getItemKey(items[0]) === baseline.firstKey
            : (!baseline.firstSig || norm(items[0].textContent).slice(0, 80) === baseline.firstSig);
        if (headSame) {
            return items.slice(baseline.count);
        }
    }
    const lastSig = norm(items[items.length - 1].textContent).slice(0, 80);
    if (baseline.sig && lastSig !== baseline.sig) {
        // Only the very last message is known to be new
        return items.slice(-1);
    }
    return [];
};

// Only keys that hold a long numeric ID or persistent UUID still mean the same message after reload
const STABLE_ID_RE = /\d{15,}|[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/i;
const stableAnchors = (baseline) => {
    const keys = baseline.lastKeys || [];
    return keys.slice(keys.findLastIndex(k => !STABLE_ID_RE.test(k)) + 1);
};

// Our own messages sit on the right half of the chat
const isOwnMessage = (item, list, snippet, multiline) => {
    let el = item;
    for (;;) {
        const child = [...el.children].find(c => readItemText(c, multiline).includes(snippet));
        if (!child) break;
        el = child;
    }
    const range = document.createRange();
    range.selectNodeContents(el);
    const r = range.getBoundingClientRect();
    const l = list.getBoundingClientRect();
    return r.width > 0 && r.left + r.width / 2 > l.left + l.width / 2;
};

// Looks for a message from an earlier run in the open chat:
// 'sent' = it is there, 'absent' = it provably is not (safe to resend), 'unknown' = can't tell
const recheckSent = async (recheck) => {
    const snippet = Array.from(norm(recheck.message)).slice(0, 12).join('');
    if (!snippet || recheck.anchors.length === 0) return 'unknown';
    const multiline = norm(recheck.message).includes('\n');
    const itemsAfterAnchor = () => {
        const list = findMsgList();
        const items = list ? [...list.querySelectorAll('[data-e2e="dm-new-chat-item"]')] : [];
        // Only the newest message from before the click marks where the new one has to be
        const at = items.findIndex(el => getItemKey(el) === recheck.anchors.at(-1));
        return at >= 0 ? items.slice(at + 1) : null;
    };
    const matches = () => (itemsAfterAnchor() || []).filter(el => readItemText(el, multiline).includes(snippet));
    // Cached history can show the anchor well before the newest messages arrive from the server, and
    // "absent" means a resend, so the message gets the full time after the anchor is there
    await waitUntil(document.body, () => itemsAfterAnchor() !== null, 3000);
    if (!itemsAfterAnchor()) return 'unknown';
    await waitUntil(document.body, () => matches().length > 0, 3000);
    const list = findMsgList();
    if (!list || !itemsAfterAnchor()) return 'unknown';
    const found = matches().filter(el => !isRejectedItem(el, list));
    if (found.length === 0) return 'absent';
    return found.some(el => isOwnMessage(el, list, snippet, multiline)) ? 'sent' : 'unknown';
};

const isRedCssColor = (val) => {
    if (!val || val === 'none' || val === 'transparent') return false;
    const m = val.match(/rgba?\(\s*(\d+)\s*,\s*(\d+)\s*,\s*(\d+)(?:\s*,\s*([\d.]+))?\s*\)/i);
    if (!m) return false;
    const r = Number(m[1]), g = Number(m[2]), b = Number(m[3]);
    const a = m[4] === undefined ? 1 : Number(m[4]);
    return a > 0.2 && r >= 180 && g <= 95 && b <= 105;
};

const hasFailIcon = (container) => {
    if (!container) return false;
    const explicit = container.querySelector(
        '[data-e2e*="fail"], [data-e2e*="error"], [data-e2e*="resend"], [data-e2e*="retry"], [class*="Failed"], [class*="SendFail"], [aria-label*="resend" i], [aria-label*="failed" i]'
    );
    if (explicit) return true;
    const svgs = container.querySelectorAll('svg');
    for (const svg of svgs) {
        if (svg.closest('[data-e2e="dm-new-reaction-btn"], [data-e2e="dm-new-reply-btn"], [data-e2e="dm-new-more-btn"], [class*="Reaction"], [class*="reaction"]')) {
            continue;
        }
        const rect = svg.getBoundingClientRect();
        if (rect.width < 12 || rect.width > 34 || rect.height < 12 || rect.height > 34) {
            continue;
        }
        const nodes = [svg, ...svg.querySelectorAll('path, circle, rect, line, polygon, ellipse, polyline, use')];
        for (const n of nodes) {
            const st = getComputedStyle(n);
            if (isRedCssColor(st.fill) || isRedCssColor(st.stroke)) {
                return true;
            }
        }
    }
    return false;
};

const isRejectedItem = (el, list) => {
    if (!el) return false;
    if (hasFailIcon(el)) return true;
    // Check immediate single-message wrapper only (never a multi-message group container)
    const parent = el.parentElement;
    return !!(parent && parent !== list && parent.querySelectorAll('[data-e2e="dm-new-chat-item"]').length === 1 && hasFailIcon(parent));
};

const verifyCurrentChat = (message, baseline, sentKey) => {
    if (checkPrivacyBlock()) {
        return { ok: false, terminal: true, error: 'Message blocked by TikTok privacy settings' };
    }
    const list = findMsgList();
    if (!list) {
        return { ok: false, terminal: false, error: 'Message list container not found during verification' };
    }
    const items = [...list.querySelectorAll('[data-e2e="dm-new-chat-item"]')];
    const expectedNorm = norm(message);
    const multiline = expectedNorm.includes('\n');
    const snippet = Array.from(expectedNorm).slice(0, 12).join('');

    let matched = null;
    if (sentKey) {
        for (let i = items.length - 1; i >= 0; i--) {
            if (getItemKey(items[i]) === sentKey) {
                matched = items[i];
                break;
            }
        }
    }
    if (!matched) {
        const newer = getNewItemsSince(list, baseline);
        for (let i = newer.length - 1; i >= 0; i--) {
            if (snippet && readItemText(newer[i], multiline).includes(snippet) && isOwnMessage(newer[i], list, snippet, multiline)) {
                matched = newer[i];
                break;
            }
        }
    }
    if (!matched) {
        return {
            ok: false,
            terminal: false,
            error: `No new matching message appeared in chat history after send (items=${items.length}, base=${baseline.count})`
        };
    }
    if (isRejectedItem(matched, list)) {
        return { ok: false, terminal: true, error: 'TikTok rejected the message (red failure icon shown)' };
    }
    return { ok: true, terminal: true, error: '' };
};

const waitAndVerifyCurrentChat = async (message, baseline, sentKey, timeoutMs) => {
    let last = verifyCurrentChat(message, baseline, sentKey);
    if (last.ok || last.terminal) return last;
    const res = await waitUntil(findMsgList() || document.body, () => {
        last = verifyCurrentChat(message, baseline, sentKey);
        return (last.ok || last.terminal) ? last : null;
    }, timeoutMs);
    return res || last;
};

// `onSending` gets the baseline and has to finish before send is clicked
const pasteAndSubmit = async (message, onSending) => {
    if (checkPrivacyBlock()) {
        return { ok: false, terminal: true, error: 'Message blocked by TikTok privacy settings' };
    }
    const input = findEditor();
    if (!input) {
        return { ok: false, terminal: false, error: 'Message input not found' };
    }
    // An empty list is usually history that is still loading, and a baseline needs that history
    await waitUntil(document.body, () => !!findMsgList()?.querySelector('[data-e2e="dm-new-chat-item"]'), 3000);
    const baseline = readBaseline();
    const expectedNorm = norm(message);

    const insertExec = (clearFirst) => {
        const ed = findEditor() || input;
        ed.click();
        ed.focus();
        const sel = window.getSelection();
        const range = document.createRange();
        range.selectNodeContents(ed);
        if (!clearFirst) range.collapse(false);
        sel.removeAllRanges();
        sel.addRange(range);
        if (clearFirst) document.execCommand('delete', false);
        document.execCommand('insertText', false, message);
    };

    const bottomRoot = document.querySelector('[data-e2e="dm-new-chat-bottom"]') || document.body;
    const multiline = expectedNorm.includes('\n');
    const existing = readEditorText(input, multiline);
    if (existing !== expectedNorm) {
        let pasted = false;
        if (existing.length === 0) {
            let draftEditor = null;
            const fk = Object.keys(input).find(k => k.startsWith('__reactFiber$') || k.startsWith('__reactInternalInstance$'));
            if (fk) {
                let cur = input[fk];
                while (cur) {
                    if (cur.stateNode && cur.stateNode.editor && typeof cur.stateNode._onPaste === 'function') {
                        draftEditor = cur.stateNode;
                        break;
                    }
                    cur = cur.return;
                }
            }
            if (draftEditor) {
                try {
                    draftEditor.focus();
                    const dt = new DataTransfer();
                    dt.setData('text/plain', message);
                    draftEditor._onPaste(new ClipboardEvent('paste', { bubbles: true, cancelable: true, clipboardData: dt }));
                    pasted = !!await waitUntil(bottomRoot, () => readEditorText(findEditor(), multiline) === expectedNorm, 200);
                } catch (_) {
                    pasted = false;
                }
            }
        }
        if (!pasted) {
            const nowExisting = readEditorText(findEditor(), multiline);
            insertExec(nowExisting.length > 0);
            await waitUntil(bottomRoot, () => readEditorText(findEditor(), multiline) === expectedNorm, 200);
        }
    }

    const currentComposer = readEditorText(findEditor(), multiline);
    if (currentComposer !== expectedNorm) {
        return {
            ok: false,
            terminal: false,
            error: currentComposer.length === 0
                ? 'Composer stayed empty after typing'
                : 'Refused to send because composer still contained unrelated draft text',
            baseline
        };
    }

    const sendBtn = await waitUntil(bottomRoot, () => {
        const btn = document.querySelector('[data-e2e="dm-new-send-btn"]') || document.querySelector('[data-e2e*="send-btn"]');
        if (btn && isVisible(btn) && !btn.disabled && btn.getAttribute('aria-disabled') !== 'true') return btn;
        return null;
    }, 1500);

    if (onSending) await onSending(baseline);
    if (sendBtn) {
        if (typeof sendBtn.click === 'function') {
            sendBtn.click();
        } else {
            sendBtn.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true }));
        }
    } else {
        const ed = findEditor() || input;
        ed.dispatchEvent(new KeyboardEvent('keydown', {
            key: 'Enter', code: 'Enter', keyCode: 13, which: 13, bubbles: true, cancelable: true
        }));
    }

    const cleared = await waitUntil(bottomRoot, () => {
        const ed = findEditor();
        return !ed || !input.isConnected || readEditorText(ed, false).length === 0;
    }, 3500);
    if (!cleared) {
        // Send was already clicked; never auto-click again in this run to prevent double-sends.
        return { ok: false, terminal: true, error: 'Message stayed in input box (did not submit)', baseline };
    }

    // Quickly capture the newly appended optimistic bubble's unique key (typically <16ms; cap at 250ms)
    const snippet = Array.from(expectedNorm).slice(0, 12).join('');
    const list = findMsgList();
    let sentKey = '';
    if (list) {
        const baseKeySet = new Set(baseline.lastKeys || []);
        sentKey = (await waitUntil(list, () => {
            const newer = getNewItemsSince(list, baseline);
            for (let i = newer.length - 1; i >= 0; i--) {
                if (snippet && readItemText(newer[i], multiline).includes(snippet) && isOwnMessage(newer[i], list, snippet, multiline)) {
                    const k = getItemKey(newer[i]);
                    if (k && !baseKeySet.has(k)) {
                        const allItems = [...list.querySelectorAll('[data-e2e="dm-new-chat-item"]')];
                        if (isKeyUniqueIn(allItems, k)) return k;
                    }
                    return '__matched__';
                }
            }
            return null;
        }, 250)) || '';
        if (sentKey === '__matched__') sentKey = '';
    }

    return { ok: true, terminal: false, error: '', baseline, sentKey };
};
"#;

pub async fn get_logged_in_handle(browser: &mut BrowserSession) -> Result<Option<String>> {
    let v = browser
        .eval_json(
            r#"(() => {
                const a = document.querySelector('[data-e2e="nav-profile"]');
                const href = a?.getAttribute('href') || '';
                const m = href.match(/\/@([^/?]+)/);
                return m ? m[1] : null;
            })()"#,
        )
        .await?;
    Ok(v.as_str().map(|s| s.to_string()))
}

pub async fn open_messages_inbox(
    browser: &mut BrowserSession,
    preload_uid: Option<&str>,
    verbose: bool,
) -> Result<()> {
    let url = match preload_uid.filter(|u| is_valid_numeric_id(u)) {
        Some(uid) => format!("https://www.tiktok.com/messages?lang=en&u={uid}"),
        None => "https://www.tiktok.com/messages?lang=en".to_string(),
    };
    browser.navigate(&url).await?;

    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let eval_wait = remaining.max(Duration::from_secs(1));
        let js_timeout_ms = eval_wait
            .saturating_sub(Duration::from_millis(500))
            .max(Duration::from_millis(500))
            .as_millis();
        let js =
            INBOX_READY_OBSERVER_JS.replace("__INBOX_TIMEOUT_MS__", &js_timeout_ms.to_string());
        let v = match browser.eval_json_with_timeout(&js, eval_wait).await {
            Ok(v) => v,
            Err(err) if is_transient_nav_error(&err) => {
                sleep(Duration::from_millis(20)).await;
                continue;
            }
            Err(err) => return Err(err),
        };

        let href = v.get("href").and_then(|x| x.as_str()).unwrap_or_default();
        if is_login_url(href) {
            return Err(anyhow!(
                "TikTok redirected to /login — session expired. Run `tiktok-streak relogin`."
            ));
        }
        if v.get("captcha").and_then(|x| x.as_bool()).unwrap_or(false) {
            return Err(anyhow!(
                "TikTok showed a verification/CAPTCHA prompt — run `tiktok-streak login` interactively."
            ));
        }
        let count = v.get("count").and_then(|x| x.as_u64()).unwrap_or(0);
        let empty = v
            .get("emptyInbox")
            .and_then(|x| x.as_bool())
            .unwrap_or(false);
        if count > 0 || empty {
            if verbose {
                println!(
                    "  [inbox] Ready ({}).",
                    if count > 0 {
                        format!("{count} rows visible")
                    } else {
                        "empty inbox".to_string()
                    }
                );
            }
            return Ok(());
        }
        if v.get("timedOut").and_then(|x| x.as_bool()).unwrap_or(false) {
            break;
        }
        sleep(Duration::from_millis(25)).await;
    }

    Err(anyhow!(
        "Timed out waiting for TikTok /messages inbox to load (20s)."
    ))
}

/// Whether the inbox has loaded in the current page, without a login redirect or CAPTCHA.
pub async fn inbox_is_open(browser: &mut BrowserSession) -> Result<bool> {
    // An empty inbox only counts after 1.5s without rows
    let js = INBOX_READY_OBSERVER_JS.replace("__INBOX_TIMEOUT_MS__", "2500");
    let v = browser.eval_json(&js).await?;
    let rows = v.get("count").and_then(|x| x.as_u64()).unwrap_or(0);
    let empty = v.get("emptyInbox").and_then(|x| x.as_bool());
    Ok(rows > 0 || empty.unwrap_or(false))
}

/// High-speed single-CDP-call batched engine for sidebar conversations:
/// 1. Pass 1: clicks each target by immutable `data-conversation-id`, waits via `MutationObserver`
///    on `document.body` for header + message-list transition, pastes via Draft.js, clicks send,
///    records `dispatchedAt` and unique optimistic React fiber key.
///    Right before each send click it reports the target, and `on_sending` gets that report.
/// 2. Pass 2 (overlapped settle!): sweeps dispatched targets in chronological order `0..N-1`,
///    sleeping only `max(0, settle_ms - elapsed_since_dispatch)` per target — overlapping earlier
///    switches with later targets' server settle windows while guaranteeing every target gets >= `settle_ms`!
#[allow(clippy::too_many_arguments)]
pub async fn run_sidebar_batch(
    browser: &mut BrowserSession,
    specs: &[BatchTargetSpec],
    preload_cid: Option<&str>,
    preload_uid: Option<&str>,
    pacing_ms: u64,
    settle_ms: u64,
    verify_delivery: bool,
    max_retries: u8,
    time_left: Duration,
    on_sending: &mut dyn FnMut(usize, Vec<String>) -> Result<()>,
) -> Result<BatchRunResponse> {
    let specs_json = serde_json::to_string(specs)?;
    let preload_cid_json = serde_json::to_string(&preload_cid.unwrap_or(""))?;
    let preload_uid_json = serde_json::to_string(&preload_uid.unwrap_or(""))?;
    let verify_flag = if verify_delivery { "true" } else { "false" };
    let unknown_json = serde_json::to_string(EARLIER_SEND_UNKNOWN)?;

    // Size the batch timeout from config bounds and stay strictly within `time_left` so JS
    // deadlines always finish cleanly before the outer `tokio::time::timeout` drops the browser.
    let pacing_secs = pacing_ms.div_ceil(1000);
    let settle_secs = settle_ms.div_ceil(1000);
    let estimated_secs =
        25 + settle_secs + (specs.len() as u64) * (4 + pacing_secs + (max_retries as u64) * 3);
    let remaining_secs = time_left.as_secs().max(1);
    let max_allowed = if remaining_secs > 15 {
        remaining_secs.saturating_sub(10)
    } else {
        remaining_secs.saturating_sub(3).max(5).min(remaining_secs)
    };
    let cdp_timeout_secs = estimated_secs.min(max_allowed);
    let verify_reserve_secs = if verify_delivery {
        ((specs.len() as u64) * 2 + settle_secs + 4).clamp(12, 25)
    } else {
        settle_secs + 5
    }
    .min(cdp_timeout_secs.saturating_sub(4));
    let verify_deadline_ms = cdp_timeout_secs.saturating_sub(3).max(2) * 1000;
    let dispatch_deadline_ms = cdp_timeout_secs.saturating_sub(verify_reserve_secs).max(2) * 1000;

    let js = format!(
        r#"(() => {{
        const batch = window.__tsBatch = {{ sending: [], done: null, error: null, wake: null, acked: null }};
        const wake = () => {{ if (batch.wake) batch.wake(); }};
        // Resolves once the send is on record, see the loop below
        const reportSending = (idx, anchors) => new Promise((resolve) => {{
            batch.acked = resolve;
            batch.sending.push({{ idx, anchors }});
            wake();
        }});
        (async () => {{
            {SHARED_DOM_HELPERS}
            const specs = {specs_json};
            const preloadCid = {preload_cid_json};
            const preloadUid = {preload_uid_json};
            const pacingMs = {pacing_ms};
            const settleMs = {settle_ms};
            const doVerify = {verify_flag};
            const maxRetries = {max_retries};
            const dispatchDeadline = performance.now() + {dispatch_deadline_ms};
            const verifyDeadline = performance.now() + {verify_deadline_ms};
            let currentActiveCid = null; // null = nothing clicked yet, '' = clicked but not open yet
            let pendingSwitch = null;

            const findRowByCid = async (cid) => {{
                const sel = `[data-conversation-id="${{CSS.escape(cid)}}"]`;
                let el = document.querySelector(sel);
                if (el) return el;

                let scroller = findScroller();
                // Wait briefly in case IM store is still streaming initial rows into the sidebar
                const waitRoot = scroller || document.body;
                await waitUntil(
                    waitRoot,
                    () => {{
                        const found = document.querySelector(sel);
                        if (found) return found;
                        const s = findScroller();
                        return (s && s.scrollHeight > s.clientHeight + 10) ? s : null;
                    }},
                    1500
                );
                el = document.querySelector(sel);
                if (el) return el;

                scroller = findScroller();
                if (!scroller) return null;
                scroller.scrollTop = 0;
                el = await waitUntil(scroller, () => document.querySelector(sel), 120);
                if (el) return el;

                const stepPx = Math.max(200, Math.floor(scroller.clientHeight * 0.7));
                for (let step = 0; step < 50; step++) {{
                    const prevTop = scroller.scrollTop;
                    const prevHeight = scroller.scrollHeight;
                    scroller.scrollTop += stepPx;
                    el = await waitUntil(scroller, () => document.querySelector(sel), 140);
                    if (el) return el;
                    if (scroller.scrollTop <= prevTop) {{
                        // Wait once for lazy-loaded older sidebar page before giving up
                        const grew = await waitUntil(
                            scroller,
                            () => document.querySelector(sel) || scroller.scrollHeight > prevHeight + 20,
                            1200
                        );
                        el = document.querySelector(sel);
                        if (el) return el;
                        if (!grew) break;
                    }}
                }}
                return null;
            }};

            const openByCid = async (cid, maxWaitMs = 6000) => {{
                const wrap = await findRowByCid(cid);
                if (!wrap) return {{ found: false, header: '', blocked: '', switchFailed: false }};
                const clickable =
                    wrap.querySelector('[data-e2e="dm-new-conversation-item"]') ||
                    wrap.closest('[data-e2e="dm-new-conversation-item"]') ||
                    wrap;

                // After a timeout the chat may have opened late, so a retry compares with the pane as
                // it was before the first click
                if (pendingSwitch?.cid !== cid) {{
                    const prevItems = [...(findMsgList()?.querySelectorAll('[data-e2e="dm-new-chat-item"]') || [])];
                    pendingSwitch = {{ cid, header: readHeader(), lastNode: prevItems.at(-1) || null, firstOpen: currentActiveCid === null }};
                }}
                const prevHeader = pendingSwitch.header;
                const prevNick = prevHeader.split('|')[0] || '';
                const prevLastNode = pendingSwitch.lastNode;
                const readRowNick = (r) => {{
                    const el = r.querySelector('[data-e2e="dm-new-conversation-nickname"], [class*="InfoNickname"], [class*="Nickname"]');
                    return (el?.textContent || '').trim() || ((r.innerText || '').split('\n')[0] || '').trim();
                }};
                const rowNick = readRowNick(wrap);
                const selectedOther = (() => {{
                    const sel = document.querySelector('[data-conversation-id][aria-selected="true"], [data-conversation-id]:has([aria-selected="true"])');
                    const sc = sel ? sel.getAttribute('data-conversation-id') : '';
                    return sc && sc !== cid;
                }})();
                const autoOpenedMatch =
                    pendingSwitch.firstOpen &&
                    !selectedOther &&
                    prevNick.length > 0 &&
                    rowNick.length > 0 &&
                    rowNick.toLowerCase() === prevNick.toLowerCase();
                const urlUid = (() => {{
                    try {{ return new URLSearchParams(window.location.search).get('u') || ''; }} catch (_) {{ return ''; }}
                }})();
                const headerConflicts =
                    prevNick.length > 0 &&
                    rowNick.length > 0 &&
                    rowNick.toLowerCase() !== prevNick.toLowerCase();
                const preloadedMatch =
                    pendingSwitch.firstOpen &&
                    preloadCid &&
                    cid === preloadCid &&
                    preloadUid &&
                    urlUid === preloadUid &&
                    cid.split(':').includes(preloadUid) &&
                    !selectedOther &&
                    !headerConflicts;
                const knownActive =
                    (currentActiveCid !== null && currentActiveCid === cid) ||
                    clickable.getAttribute('aria-selected') === 'true' ||
                    wrap.getAttribute('aria-selected') === 'true' ||
                    !!wrap.querySelector('[aria-selected="true"]') ||
                    preloadedMatch;

                const rect = clickable.getBoundingClientRect();
                if (rect.top < 0 || rect.bottom > window.innerHeight) {{
                    clickable.scrollIntoView({{ block: 'center' }});
                }}
                clickable.click();

                // A matching nickname alone may be a different friend with the same name, so compare
                // only sibling row nicknames (never message previews). When this is the top row and
                // no sibling shares its nickname, avoid stalling 1.5s on an already-open chat.
                const twin = autoOpenedMatch && [...document.querySelectorAll('[data-conversation-id]')].some(
                    r => r !== wrap && r.getAttribute('data-conversation-id') !== cid &&
                        readRowNick(r).toLowerCase() === rowNick.toLowerCase()
                );
                const isFirstRow = document.querySelector('[data-conversation-id]') === wrap;
                // The open chat is only the top row if TikTok picked it, not if it was preloaded for
                // another target (who may share this nickname and be missing from the sidebar).
                const preloadedOther = !!preloadUid && !cid.split(':').includes(preloadUid);
                const paneChanged = () =>
                    readHeader() !== prevHeader || !!(prevLastNode && !prevLastNode.isConnected);
                // Only the top row or the preloaded chat can be open before the first click. Any other
                // row with the same nickname has to change the pane, or it is somebody else's chat.
                // TikTok may drop `?u=` from the URL, so a preloaded chat below the top row still counts
                // when clicking it changes nothing.
                const preloadedHere = !!preloadUid && cid === preloadCid;
                const alreadyActive =
                    knownActive ||
                    (autoOpenedMatch &&
                        !preloadedOther &&
                        ((isFirstRow && !twin) ||
                            ((isFirstRow || preloadedHere) &&
                                !(await waitUntil(document.body, paneChanged, twin ? 5000 : 1500)))));

                // Until the switch is confirmed no chat counts as open, the old one included.
                // Save prevActiveCid so a timeout that never moved the pane doesn't lose track of it.
                const prevActiveCid = currentActiveCid;
                currentActiveCid = '';
                const switchBudget = Math.max(400, Math.min(6000, maxWaitMs));
                const switched = await waitUntil(document.body, () => {{
                    const h = readHeader();
                    const ed = findEditor();
                    const blocked = checkPrivacyBlock();
                    if (h === '|' || h === '|@' || (!ed && !blocked)) return null;
                    if (alreadyActive) return {{ header: h, blocked }};
                    const unmountedPrev = !!(prevLastNode && !prevLastNode.isConnected);
                    if (h === prevHeader && !unmountedPrev) return null;
                    if (prevLastNode && prevLastNode.isConnected) return null;
                    return {{ header: h, blocked }};
                }}, switchBudget);

                if (!switched) {{
                    if (!paneChanged()) currentActiveCid = prevActiveCid;
                    return {{ found: true, header: '', blocked: '', switchFailed: true }};
                }}
                // Wait briefly if the newly switched chat's message list hasn't painted its items yet
                // (0ms if already mounted; avoids racing an empty list during baseline/verify).
                const listNow = findMsgList();
                const listWait = Math.min(1000, Math.max(200, maxWaitMs - 500));
                if (!switched.blocked && (!listNow || listNow.querySelectorAll('[data-e2e="dm-new-chat-item"]').length === 0)) {{
                    await waitUntil(document.body, () => {{
                        const l = findMsgList();
                        return l && l.querySelectorAll('[data-e2e="dm-new-chat-item"]').length > 0;
                    }}, listWait);
                }}
                currentActiveCid = cid;
                pendingSwitch = null;
                return {{ found: true, header: switched.header, blocked: switched.blocked, switchFailed: false }};
            }};

            const isAuthBlocked = () =>
                (window.location.href || '').toLowerCase().includes('tiktok.com/login') || hasVisibleCaptcha();

            const outMap = new Map();
            const dispatched = [];
            const tDispatchStart = performance.now();
            let authBlocked = false;

            // ── Pass 1: Pipelined dispatch via MutationObserver ──
            for (let i = 0; i < specs.length; i++) {{
                const spec = specs[i];
                const tItem = performance.now();

                if (performance.now() >= dispatchDeadline) {{
                    for (let j = i; j < specs.length; j++) {{
                        outMap.set(specs[j].idx, {{
                            idx: specs[j].idx, status: 'failed', header: '',
                            error: 'Stopped dispatch before batch timeout to reserve time for verification',
                            dispatch_ms: 0, verify_ms: 0
                        }});
                    }}
                    break;
                }}

                if (isAuthBlocked()) {{
                    const errMsg = hasVisibleCaptcha()
                        ? 'TikTok CAPTCHA/verification shown — run `tiktok-streak login`'
                        : 'TikTok login required';
                    outMap.set(spec.idx, {{
                        idx: spec.idx, status: 'auth_required', header: '', error: errMsg,
                        dispatch_ms: Math.round(performance.now() - tItem), verify_ms: 0
                    }});
                    for (const d of dispatched) {{
                        outMap.set(d.spec.idx, {{
                            idx: d.spec.idx, status: 'unconfirmed', header: d.header,
                            error: 'Dispatched before auth/CAPTCHA abort (unverified)',
                            dispatch_ms: d.dispatchMs, verify_ms: 0
                        }});
                    }}
                    for (let j = i + 1; j < specs.length; j++) {{
                        outMap.set(specs[j].idx, {{
                            idx: specs[j].idx, status: 'failed', header: '',
                            error: 'Skipped due to earlier auth/CAPTCHA abort',
                            dispatch_ms: 0, verify_ms: 0
                        }});
                    }}
                    return {{
                        results: specs.map(s => outMap.get(s.idx)),
                        dispatch_total_ms: Math.round(performance.now() - tDispatchStart),
                        settle_ms: 0,
                        verify_total_ms: 0,
                        auth_blocked: true
                    }};
                }}

                let attemptOk = false;
                let lastErr = 'Unknown error';
                let lastHeader = '';
                let notInSidebar = false;
                let savedBaseline = null;
                let savedSentKey = '';
                let recheck = spec.recheck || null;
                let recheckResult = '';
                let clicked = false;

                // Duplicate guard: true if a click of this run did send the message after all, going
                // only by strictly newer messages than before the click
                const alreadyArrived = () => {{
                    const list = findMsgList();
                    if (!savedBaseline || !list) return false;
                    const expNorm = norm(spec.message);
                    const multi = expNorm.includes('\n');
                    const snip = Array.from(expNorm).slice(0, 12).join('');
                    const hit = getNewItemsSince(list, savedBaseline).findLast(
                        el => snip && readItemText(el, multi).includes(snip) && isOwnMessage(el, list, snip, multi)
                    );
                    if (!hit) return false;
                    const k = getItemKey(hit);
                    if (k && !(savedBaseline.lastKeys || []).includes(k)) {{
                        const allItems = [...list.querySelectorAll('[data-e2e="dm-new-chat-item"]')];
                        if (isKeyUniqueIn(allItems, k)) savedSentKey = k;
                    }}
                    attemptOk = true;
                    return true;
                }};

                for (let attempt = 1; attempt <= maxRetries; attempt++) {{
                    if (attempt > 1) {{
                        if (performance.now() >= dispatchDeadline || isAuthBlocked()) break;
                        await sleep(400);
                    }}
                    const opened = await openByCid(spec.cid);
                    if (!opened.found) {{
                        notInSidebar = true;
                        break;
                    }}
                    if (opened.switchFailed) {{
                        lastErr = 'Chat pane did not switch within 6s';
                        continue;
                    }}
                    lastHeader = opened.header;
                    if (opened.blocked) {{
                        lastErr = 'Message blocked by TikTok privacy settings';
                        break;
                    }}

                    if (recheck) {{
                        recheckResult = await recheckSent(recheck);
                        if (recheckResult !== 'absent') break;
                        recheck = null;
                    }}

                    if (alreadyArrived()) break;

                    const sendRes = await pasteAndSubmit(
                        spec.message,
                        (baseline) => {{ clicked = true; return reportSending(spec.idx, stableAnchors(baseline)); }}
                    );
                    if (sendRes.baseline && !(savedBaseline && savedBaseline.count > 0)) savedBaseline = sendRes.baseline;
                    if (sendRes.ok) {{
                        savedSentKey = sendRes.sentKey || '';
                        attemptOk = true;
                        break;
                    }}
                    lastErr = sendRes.error || 'Dispatch failed';
                    if (sendRes.terminal || clicked) break;
                }}
                if (!attemptOk && clicked && !notInSidebar) {{
                    await waitUntil(findMsgList() || document.body, () => alreadyArrived(), 400);
                }}

                const dispatchMs = Math.round(performance.now() - tItem);
                if (notInSidebar && clicked) {{
                    outMap.set(spec.idx, {{
                        idx: spec.idx, status: 'unconfirmed', header: lastHeader,
                        error: 'Chat disappeared from the sidebar after sending',
                        dispatch_ms: dispatchMs, verify_ms: 0
                    }});
                }} else if (notInSidebar) {{
                    outMap.set(spec.idx, {{
                        idx: spec.idx, status: 'not_in_sidebar', header: '', error: '',
                        dispatch_ms: dispatchMs, verify_ms: 0
                    }});
                }} else if (recheckResult === 'sent') {{
                    outMap.set(spec.idx, {{
                        idx: spec.idx, status: 'ok', header: lastHeader, error: '',
                        dispatch_ms: dispatchMs, verify_ms: 0
                    }});
                }} else if (recheckResult === 'unknown') {{
                    outMap.set(spec.idx, {{
                        idx: spec.idx, status: 'unconfirmed', header: lastHeader,
                        error: {unknown_json},
                        dispatch_ms: dispatchMs, verify_ms: 0
                    }});
                }} else if (attemptOk) {{
                    dispatched.push({{
                        spec,
                        header: lastHeader,
                        baseline: savedBaseline || {{ count: 0, lastKey: '', sig: '' }},
                        sentKey: savedSentKey,
                        dispatchedAt: performance.now(),
                        dispatchMs
                    }});
                    if (pacingMs > 0 && i + 1 < specs.length) await sleep(pacingMs);
                }} else {{
                    outMap.set(spec.idx, {{
                        // After a click the text may still have gone out late, so the next run looks first
                        idx: spec.idx, status: clicked ? 'unconfirmed' : 'failed',
                        header: lastHeader, error: lastErr,
                        dispatch_ms: dispatchMs, verify_ms: 0
                    }});
                }}
            }}

            const dispatchTotalMs = Math.round(performance.now() - tDispatchStart);

            // ── Pass 2: Overlapped-settle chronological verification sweep ──
            let totalWaitSettleMs = 0;
            const tVerifyStart = performance.now();
            if (dispatched.length > 0) {{
                if (!doVerify) {{
                    const last = dispatched[dispatched.length - 1];
                    const rem = Math.max(0, settleMs - (performance.now() - last.dispatchedAt));
                    if (rem > 0) {{
                        const ts = performance.now();
                        await sleep(rem);
                        totalWaitSettleMs += Math.round(performance.now() - ts);
                    }}
                    for (const d of dispatched) {{
                        outMap.set(d.spec.idx, {{
                            idx: d.spec.idx, status: 'ok', header: d.header, error: '',
                            dispatch_ms: d.dispatchMs, verify_ms: 0
                        }});
                    }}
                }} else {{
                    // Sending bumped messaged chats to the top of the sidebar; scroll top once for instant hits
                    const scroller = findScroller();
                    if (scroller) scroller.scrollTop = 0;

                    // Verify in chronological order (0..N-1) so earlier targets' switches overlap with
                    // later targets' server settle time, while every target still gets >= settleMs!
                    for (let k = 0; k < dispatched.length; k++) {{
                        const d = dispatched[k];
                        const tV = performance.now();

                        const budgetLeft = verifyDeadline - performance.now();
                        if (budgetLeft <= 1500) {{
                            for (let r = k; r < dispatched.length; r++) {{
                                const remItem = dispatched[r];
                                outMap.set(remItem.spec.idx, {{
                                    idx: remItem.spec.idx, status: 'unconfirmed', header: remItem.header,
                                    error: 'Stopped verification before batch timeout to preserve verified results',
                                    dispatch_ms: remItem.dispatchMs, verify_ms: 0
                                }});
                            }}
                            break;
                        }}

                        if (isAuthBlocked()) {{
                            authBlocked = true;
                            const errMsg = hasVisibleCaptcha()
                                ? 'TikTok CAPTCHA/verification shown during verification'
                                : 'TikTok login required during verification';
                            outMap.set(d.spec.idx, {{
                                idx: d.spec.idx, status: 'unconfirmed', header: d.header, error: errMsg,
                                dispatch_ms: d.dispatchMs, verify_ms: Math.round(performance.now() - tV)
                            }});
                            for (let r = k + 1; r < dispatched.length; r++) {{
                                const remItem = dispatched[r];
                                outMap.set(remItem.spec.idx, {{
                                    idx: remItem.spec.idx, status: 'unconfirmed', header: remItem.header,
                                    error: 'Skipped verification due to auth/CAPTCHA abort',
                                    dispatch_ms: remItem.dispatchMs, verify_ms: 0
                                }});
                            }}
                            break;
                        }}

                        // A chat that timed out in pass 1 can still open later and take over the pane
                        const headerNick = (h) => h.split('|')[0];
                        const otherChatOpen = () => headerNick(readHeader()) !== headerNick(d.header);
                        if (currentActiveCid !== d.spec.cid || otherChatOpen()) {{
                            if (currentActiveCid === d.spec.cid) currentActiveCid = '';
                            const openBudget = Math.max(400, verifyDeadline - performance.now() - 800);
                            const opened = await openByCid(d.spec.cid, openBudget);
                            if (!opened.found || opened.switchFailed) {{
                                outMap.set(d.spec.idx, {{
                                    idx: d.spec.idx, status: 'unconfirmed', header: d.header,
                                    error: 'Verification could not reopen chat',
                                    dispatch_ms: d.dispatchMs,
                                    verify_ms: Math.round(performance.now() - tV)
                                }});
                                continue;
                            }}
                        }}

                        const remainingSettle = Math.max(0, settleMs - (performance.now() - d.dispatchedAt));
                        if (performance.now() + remainingSettle + 800 >= verifyDeadline) {{
                            for (let r = k; r < dispatched.length; r++) {{
                                const remItem = dispatched[r];
                                outMap.set(remItem.spec.idx, {{
                                    idx: remItem.spec.idx, status: 'unconfirmed', header: remItem.header,
                                    error: 'Stopped verification before batch timeout to preserve verified results',
                                    dispatch_ms: remItem.dispatchMs, verify_ms: 0
                                }});
                            }}
                            break;
                        }}
                        if (remainingSettle > 0) {{
                            const ts = performance.now();
                            await sleep(remainingSettle);
                            totalWaitSettleMs += Math.round(performance.now() - ts);
                        }}

                        const verifyWait = Math.min(1200, Math.max(150, verifyDeadline - performance.now() - 300));
                        let v = await waitAndVerifyCurrentChat(d.spec.message, d.baseline, d.sentKey, verifyWait);
                        if (otherChatOpen()) v = {{ ok: false, terminal: false, error: 'Another chat opened during verification' }};
                        outMap.set(d.spec.idx, {{
                            idx: d.spec.idx,
                            // Terminal means TikTok itself showed the message as rejected
                            status: v.ok ? 'ok' : (v.terminal ? 'failed' : 'unconfirmed'),
                            header: d.header,
                            error: v.error || '',
                            dispatch_ms: d.dispatchMs,
                            verify_ms: Math.round(performance.now() - tV)
                        }});
                    }}
                }}
            }}
            const verifyTotalMs = Math.round(performance.now() - tVerifyStart);

            return {{
                results: specs.map(s => outMap.get(s.idx)),
                dispatch_total_ms: dispatchTotalMs,
                settle_ms: totalWaitSettleMs,
                verify_total_ms: verifyTotalMs,
                auth_blocked: authBlocked
            }};
        }})().then(
            (res) => {{ batch.done = res; wake(); }},
            (err) => {{ batch.error = String((err && err.stack) || err); wake(); }}
        );
        return true;
        }})()"#
    );

    // The batch runs in the page while this loop waits for its reports. A send is only clicked after
    // the next poll has told the page that it is on record, so a page reload, browser crash or
    // timeout half way can't leave a sent message behind that nobody knows about.
    let deadline = Instant::now() + Duration::from_secs(cdp_timeout_secs);
    browser
        .eval_json_with_timeout(&js, Duration::from_secs(cdp_timeout_secs))
        .await?;
    let mut seen = 0usize;
    loop {
        let wait = deadline.saturating_duration_since(Instant::now());
        if wait.is_zero() {
            return Err(anyhow!("Batch timed out after {cdp_timeout_secs}s"));
        }
        let poll_js = format!(
            r#"(async () => {{
                const b = window.__tsBatch;
                if (!b) return {{ lost: true }};
                if (b.acked && b.sending.length === {seen}) {{ b.acked(); b.acked = null; }}
                if (b.sending.length <= {seen} && !b.done && !b.error) {{
                    await new Promise((r) => {{
                        let timer = null;
                        const done = () => {{ if (timer) clearTimeout(timer); b.wake = null; r(); }};
                        b.wake = done;
                        timer = setTimeout(done, 2000);
                    }});
                }}
                return {{ sending: b.sending.slice({seen}), done: b.done, error: b.error }};
            }})()"#
        );
        let progress: BatchProgress =
            serde_json::from_value(browser.eval_json_with_timeout(&poll_js, wait).await?)?;
        if progress.lost {
            return Err(anyhow!("TikTok page reloaded during the batch"));
        }
        seen += progress.sending.len();
        for ev in progress.sending {
            on_sending(ev.idx, ev.anchors)?;
        }
        if let Some(err) = progress.error {
            return Err(anyhow!("JS evaluation error: {err}"));
        }
        if let Some(done) = progress.done {
            return Ok(done);
        }
    }
}

/// Fallback path for DM targets not currently present in the inbox sidebar (navigates via immutable `u=<uid>`).
/// Once send was clicked in any attempt, a later failure (page timeout, CAPTCHA, text still in the box)
/// doesn't prove that the message stayed behind, so that is reported as submitted but unverified.
#[allow(clippy::too_many_arguments)]
pub async fn send_dm_via_uid_fallback(
    browser: &mut BrowserSession,
    target: &Target,
    message: &str,
    recheck: Option<&Recheck>,
    settle_ms: u64,
    verify_delivery: bool,
    max_retries: u8,
    verbose: bool,
    on_sending: &mut dyn FnMut(Vec<String>) -> Result<()>,
) -> Result<(DispatchOutcome, Option<VerifyOutcome>)> {
    let mut clicked = false;
    let (mut dispatch, mut verify) = try_uid_fallback(
        browser,
        target,
        message,
        recheck,
        settle_ms,
        verify_delivery,
        max_retries,
        verbose,
        on_sending,
        &mut clicked,
    )
    .await?;
    if clicked && !dispatch.submitted {
        dispatch.submitted = true;
        verify = Some(VerifyOutcome {
            verified: false,
            rejected: false,
            error: dispatch.error.take(),
        });
    }
    Ok((dispatch, verify))
}

#[allow(clippy::too_many_arguments)]
async fn try_uid_fallback(
    browser: &mut BrowserSession,
    target: &Target,
    message: &str,
    recheck: Option<&Recheck>,
    settle_ms: u64,
    verify_delivery: bool,
    max_retries: u8,
    verbose: bool,
    on_sending: &mut dyn FnMut(Vec<String>) -> Result<()>,
    clicked_once: &mut bool,
) -> Result<(DispatchOutcome, Option<VerifyOutcome>)> {
    let uid = target
        .user_id
        .as_deref()
        .filter(|s| is_valid_numeric_id(s))
        .ok_or_else(|| {
            anyhow!(
                "Target {} has no valid numeric user_id for fallback",
                target.label
            )
        })?;

    let mut recheck = recheck.cloned();
    let mut last_result = (
        DispatchOutcome {
            submitted: false,
            error: Some("Fallback dispatch did not complete".into()),
            auth_required: false,
        },
        None,
    );

    for attempt in 1..=max_retries.max(1) {
        if attempt > 1 {
            sleep(Duration::from_millis(500)).await;
        }
        let _ = browser.eval_json("window.__tsNavMarker = 1; true").await;
        let url = format!("https://www.tiktok.com/messages?lang=en&u={uid}");
        if verbose {
            println!("  [fallback] Navigating directly to {url} (attempt {attempt})");
        }
        browser.navigate(&url).await?;

        let uid_json = serde_json::to_string(uid)?;
        let poll_js = format!(
            r#"(() => {{
                if (window.__tsNavMarker === 1) return {{ ready: false }};
                const href = window.location.href || '';
                const isVis = (el) => {{
                    if (!el) return false;
                    const r = el.getBoundingClientRect();
                    if (!r || r.width <= 0 || r.height <= 0) return false;
                    const s = getComputedStyle(el);
                    return s.display !== 'none' && s.visibility !== 'hidden' && s.opacity !== '0';
                }};
                let captcha = false;
                for (const n of document.querySelectorAll('[id*="captcha"], [class*="captcha-verify"], #captcha_container, [data-e2e*="captcha"]')) {{
                    if (isVis(n)) {{ captcha = true; break; }}
                }}
                if (!captcha) {{
                    for (const d of document.querySelectorAll('[role="dialog"], [class*="Captcha"], [class*="VerifyModal"]')) {{
                        if (!isVis(d)) continue;
                        const t = (d.textContent || '').toLowerCase();
                        if (t.includes('verify to continue') || t.includes('drag the slider to fit the puzzle')) {{ captcha = true; break; }}
                    }}
                }}
                const privacyPhrases = [
                    'you can only send messages to friends',
                    "due to this user's privacy settings",
                    'cannot send messages to this user',
                    "you can't send messages",
                    'cannot send more messages'
                ];
                const bottomTxt = (document.querySelector('[data-e2e="dm-new-chat-bottom"], [data-e2e="message-input-area"]')?.textContent || '').toLowerCase();
                let privacyBlocked = privacyPhrases.some(p => bottomTxt.includes(p));
                if (!privacyBlocked) {{
                    for (const n of document.querySelectorAll('[data-e2e="dm-warning"], [data-e2e*="privacy"], [class*="Privacy"], [class*="CannotSend"]')) {{
                        if (n.closest('[data-e2e="dm-new-chat-item"]')) continue;
                        const txt = (n.textContent || '').toLowerCase();
                        if (privacyPhrases.some(p => txt.includes(p))) {{ privacyBlocked = true; break; }}
                    }}
                }}
                const hasEd = !!document.querySelector('[data-e2e="message-input-area"] [contenteditable="true"]');
                const nick = document.querySelector('[data-e2e="dm-new-chat-nickname"]')?.textContent?.trim() || '';
                const handle = document.querySelector('[data-e2e="chat-uniqueid"]')?.textContent?.trim() || '';
                const list = document.querySelector('[data-e2e="dm-new-message-list"], [data-e2e="message-list"]');
                const urlHasUid = (() => {{
                    try {{ return new URLSearchParams(window.location.search).get('u') === {uid_json}; }} catch (_) {{ return false; }}
                }})();
                const selectedCid = document.querySelector('[data-conversation-id][aria-selected="true"], [data-conversation-id]:has([aria-selected="true"])')?.getAttribute('data-conversation-id') || '';
                const cidMismatch = selectedCid.length > 0 && !selectedCid.split(':').includes({uid_json});
                return {{
                    ready: urlHasUid && !cidMismatch && (hasEd || privacyBlocked) && (nick.length > 0 || handle.length > 0) && !!list,
                    href,
                    captcha,
                    privacyBlocked
                }};
            }})()"#
        );

        let deadline = Instant::now() + Duration::from_secs(15);
        let mut ready = false;
        while Instant::now() < deadline {
            match browser.eval_json(&poll_js).await {
                Ok(v) => {
                    let href = v.get("href").and_then(|x| x.as_str()).unwrap_or_default();
                    if is_login_url(href) {
                        return Ok((
                            DispatchOutcome {
                                submitted: false,
                                error: Some("TikTok login required".into()),
                                auth_required: true,
                            },
                            None,
                        ));
                    }
                    if v.get("captcha").and_then(|x| x.as_bool()).unwrap_or(false) {
                        return Ok((
                            DispatchOutcome {
                                submitted: false,
                                error: Some(
                                    "TikTok CAPTCHA/verification shown — run `tiktok-streak login`"
                                        .into(),
                                ),
                                auth_required: true,
                            },
                            None,
                        ));
                    }
                    if v.get("privacyBlocked")
                        .and_then(|x| x.as_bool())
                        .unwrap_or(false)
                    {
                        return Ok((
                            DispatchOutcome {
                                submitted: false,
                                error: Some("Message blocked by TikTok privacy settings".into()),
                                auth_required: false,
                            },
                            None,
                        ));
                    }
                    if v.get("ready").and_then(|x| x.as_bool()).unwrap_or(false) {
                        ready = true;
                        break;
                    }
                }
                Err(err) if is_transient_nav_error(&err) => {}
                Err(err) => return Err(err),
            }
            sleep(Duration::from_millis(45)).await;
        }

        if !ready {
            last_result = (
                DispatchOutcome {
                    submitted: false,
                    error: Some(format!("Timed out waiting for chat editor via u={uid}")),
                    auth_required: false,
                },
                None,
            );
            continue;
        }

        // Recheck first if an earlier attempt/run left an unconfirmed send; short-circuit before sending.
        if let Some(rc) = recheck.take() {
            let recheck_json = serde_json::to_string(&rc)?;
            let look = browser
                .eval_json(&format!(
                    r#"(async () => {{
                        {SHARED_DOM_HELPERS}
                        return await recheckSent({recheck_json});
                    }})()"#
                ))
                .await?;
            let earlier = look.as_str();
            if earlier != Some("absent") {
                let verified = earlier == Some("sent");
                return Ok((
                    DispatchOutcome {
                        submitted: true,
                        error: None,
                        auth_required: false,
                    },
                    Some(VerifyOutcome {
                        verified,
                        rejected: false,
                        error: (!verified).then(|| EARLIER_SEND_UNKNOWN.into()),
                    }),
                ));
            }
        }

        // Mirror `run_sidebar_batch`'s pre-click barrier: record anchors right before `sendBtn.click()`
        // inside `pasteAndSubmit`, so pre-click errors never leave bogus unconfirmed records in state.json.
        let msg_json = serde_json::to_string(message)?;
        let verify_flag = if verify_delivery { "true" } else { "false" };
        let start_js = format!(
            r#"(() => {{
                const fb = window.__tsFallback = {{ sending: null, done: null, error: null, wake: null, acked: null }};
                const wake = () => {{ if (fb.wake) fb.wake(); }};
                const reportSending = (anchors) => new Promise((resolve) => {{
                    fb.acked = resolve;
                    fb.sending = anchors;
                    wake();
                }});
                (async () => {{
                    {SHARED_DOM_HELPERS}
                    if ((window.location.href || '').toLowerCase().includes('tiktok.com/login') || hasVisibleCaptcha()) {{
                        return {{ submitted: false, clicked: false, auth_required: true, terminal: true, error: 'TikTok auth or CAPTCHA required', verified: false }};
                    }}
                    let clicked = false;
                    const res = await pasteAndSubmit({msg_json}, (baseline) => {{
                        clicked = true;
                        return reportSending(stableAnchors(baseline));
                    }});
                    if (!res.ok) return {{ submitted: false, clicked, auth_required: false, terminal: !!res.terminal, error: res.error || 'Dispatch failed', verified: false }};
                    await sleep({settle_ms});
                    if (!{verify_flag}) return {{ submitted: true, clicked: true, auth_required: false, terminal: true, error: '', verified: true }};
                    if ((window.location.href || '').toLowerCase().includes('tiktok.com/login') || hasVisibleCaptcha()) {{
                        return {{ submitted: true, clicked: true, auth_required: true, terminal: true, error: 'TikTok auth or CAPTCHA required', verified: false }};
                    }}
                    const v = await waitAndVerifyCurrentChat({msg_json}, res.baseline || {{ count: 0, lastKey: '', lastKeys: [], sig: '' }}, res.sentKey || '', 1200);
                    return {{ submitted: true, clicked: true, auth_required: false, terminal: true, error: v.error || '', verified: v.ok, rejected: !v.ok && v.terminal }};
                }})().then(
                    (res) => {{ fb.done = res; wake(); }},
                    (err) => {{ fb.error = String((err && err.stack) || err); wake(); }}
                );
                return true;
            }})()"#
        );

        let eval_timeout = Duration::from_millis(settle_ms.saturating_add(15_000));
        let fb_deadline = Instant::now() + eval_timeout;
        browser
            .eval_json_with_timeout(&start_js, eval_timeout)
            .await?;

        let mut recorded_anchors: Option<Vec<String>> = None;
        let v = loop {
            let wait = fb_deadline.saturating_duration_since(Instant::now());
            if wait.is_zero() {
                return Err(anyhow!("Fallback send timed out"));
            }
            let ack_flag = if recorded_anchors.is_some() {
                "true"
            } else {
                "false"
            };
            let poll_fb = format!(
                r#"(async () => {{
                    const fb = window.__tsFallback;
                    if (!fb) return {{ lost: true }};
                    if ({ack_flag} && fb.acked) {{ fb.acked(); fb.acked = null; }}
                    if ((({ack_flag}) || fb.sending === null) && !fb.done && !fb.error) {{
                        await new Promise((r) => {{
                            let timer = null;
                            const done = () => {{ if (timer) clearTimeout(timer); fb.wake = null; r(); }};
                            fb.wake = done;
                            timer = setTimeout(done, 2000);
                        }});
                    }}
                    return {{
                        sending: {ack_flag} ? null : fb.sending,
                        done: fb.done,
                        error: fb.error
                    }};
                }})()"#
            );
            let prog = browser.eval_json_with_timeout(&poll_fb, wait).await?;
            if prog.get("lost").and_then(|x| x.as_bool()).unwrap_or(false) {
                return Err(anyhow!("TikTok page reloaded during fallback send"));
            }
            if recorded_anchors.is_none()
                && let Some(arr) = prog.get("sending").filter(|v| v.is_array())
            {
                let anchors: Vec<String> = serde_json::from_value(arr.clone()).unwrap_or_default();
                on_sending(anchors.clone())?;
                *clicked_once = true;
                recorded_anchors = Some(anchors);
            }
            if let Some(err) = prog.get("error").and_then(|x| x.as_str()) {
                return Err(anyhow!("JS evaluation error: {err}"));
            }
            if let Some(done) = prog.get("done").filter(|v| !v.is_null()) {
                break done.clone();
            }
        };

        let submitted = v
            .get("submitted")
            .and_then(|x| x.as_bool())
            .unwrap_or(false);
        let clicked = v.get("clicked").and_then(|x| x.as_bool()).unwrap_or(false);
        *clicked_once |= clicked;
        if let Some(anchors) = recorded_anchors.filter(|_| clicked) {
            recheck = Some(Recheck {
                message: message.to_string(),
                anchors,
            });
        } else {
            recheck = None;
        }
        let auth_required = v
            .get("auth_required")
            .and_then(|x| x.as_bool())
            .unwrap_or(false);
        let terminal = v.get("terminal").and_then(|x| x.as_bool()).unwrap_or(false);
        let verified = v.get("verified").and_then(|x| x.as_bool()).unwrap_or(false);
        let err = v
            .get("error")
            .and_then(|x| x.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let d_out = DispatchOutcome {
            submitted,
            error: if !submitted { err.clone() } else { None },
            auth_required,
        };
        let v_out = if submitted {
            Some(VerifyOutcome {
                verified,
                rejected: v.get("rejected").and_then(|x| x.as_bool()).unwrap_or(false),
                error: if !verified { err } else { None },
            })
        } else {
            None
        };

        if (submitted && verified) || auth_required || terminal {
            return Ok((d_out, v_out));
        }
        last_result = (d_out, v_out);
    }

    Ok(last_result)
}

/// Scrolls the virtualized inbox sidebar in overlapping 0.7x-viewport increments (with lazy-page wait)
/// and collects all unique conversations.
pub async fn list_inbox_conversations(
    browser: &mut BrowserSession,
) -> Result<Vec<ConversationRow>> {
    open_messages_inbox(browser, None, false).await?;
    let val = browser
        .eval_json_with_timeout(
            &format!(
                r#"(async () => {{
                {SHARED_DOM_HELPERS}
                const seen = new Map();
                const collect = () => {{
                    for (const el of document.querySelectorAll('[data-conversation-id]')) {{
                        const cid = el.getAttribute('data-conversation-id');
                        if (!cid) continue;
                        const row = el.querySelector('[data-e2e="dm-new-conversation-item"]')
                            || el.closest('[data-e2e="dm-new-conversation-item"]')
                            || el;
                        const lines = (row.innerText || '').split('\n').map(s => s.trim()).filter(Boolean);
                        const nickEl = row.querySelector('[data-e2e="dm-new-conversation-nickname"], [class*="InfoNickname"], [class*="Nickname"]');
                        const nick = (nickEl?.textContent || '').trim() || lines[0] || '(unknown)';
                        const prev = seen.get(cid);
                        if (!prev || prev.nick === '(unknown)') {{
                            seen.set(cid, {{ cid, nick, is_group: !cid.includes(':') }});
                        }}
                    }}
                }};
                // Briefly wait for DM nicknames to hydrate (groups hydrate first; DMs follow ~200ms later)
                await waitUntil(
                    document.body,
                    () => [...document.querySelectorAll('[data-conversation-id]')].some(el => {{
                        const cid = el.getAttribute('data-conversation-id') || '';
                        if (!cid.includes(':')) return false;
                        const lines = (el.innerText || '').split('\n').map(s => s.trim()).filter(Boolean);
                        return lines.length >= 2;
                    }}),
                    1500
                );
                collect();
                const scroller = findScroller();
                if (scroller && scroller !== document.body) {{
                    const stepPx = Math.max(200, Math.floor(scroller.clientHeight * 0.7));
                    for (let i = 0; i < 40; i++) {{
                        const prevTop = scroller.scrollTop;
                        const prevHeight = scroller.scrollHeight;
                        scroller.scrollTop += stepPx;
                        await sleep(120);
                        collect();
                        if (scroller.scrollTop <= prevTop) {{
                            const grew = await waitUntil(scroller, () => scroller.scrollHeight > prevHeight + 20, 1200);
                            collect();
                            if (!grew) break;
                        }}
                    }}
                    scroller.scrollTop = 0;
                }}
                return [...seen.values()];
            }})()"#
            ),
            Duration::from_secs(30),
        )
        .await?;
    Ok(serde_json::from_value(val)?)
}

pub async fn resolve_handle(
    browser: &mut BrowserSession,
    raw_handle: &str,
) -> Result<ResolvedUser> {
    let handle = validate_tiktok_handle(raw_handle)?;
    let _ = browser
        .eval_json("window.__tsResolvePrev = true; true")
        .await;

    let url = format!("https://www.tiktok.com/@{handle}?lang=en");
    browser.navigate(&url).await?;

    let handle_json = serde_json::to_string(&handle)?;
    let poll_js = format!(
        r#"(() => {{
            if (window.__tsResolvePrev) return null;
            const el = document.getElementById('__UNIVERSAL_DATA_FOR_REHYDRATION__');
            if (!el || !el.textContent) return null;
            try {{
                const json = JSON.parse(el.textContent);
                const u = json?.__DEFAULT_SCOPE__?.['webapp.user-detail']?.userInfo?.user;
                if (!u || !u.id) return null;
                const expected = {handle_json}.toLowerCase();
                if (u.uniqueId && u.uniqueId.toLowerCase() !== expected) return null;
                return {{
                    uid: String(u.id),
                    unique_id: u.uniqueId || null,
                    nickname: u.nickname || null
                }};
            }} catch {{ return null; }}
        }})()"#
    );

    let deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < deadline {
        match browser.eval_json(&poll_js).await {
            Ok(val) if !val.is_null() => return Ok(serde_json::from_value(val)?),
            Ok(_) => {}
            Err(err) if is_transient_nav_error(&err) => {}
            Err(err) => return Err(err),
        }
        sleep(Duration::from_millis(80)).await;
    }

    Err(anyhow!("Could not resolve user info for @{handle}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_tiktok_handles_and_rejects_url_injection() {
        assert_eq!(
            validate_tiktok_handle("@sunny_eri06").unwrap(),
            "sunny_eri06"
        );
        assert_eq!(validate_tiktok_handle("  d.redzaa  ").unwrap(), "d.redzaa");

        for bad in [
            "",
            "@",
            "a",
            "...",
            "../messages",
            "user?lang=zh",
            "user#frag",
            "has space",
            &"a".repeat(25),
        ] {
            assert!(
                validate_tiktok_handle(bad).is_err(),
                "expected handle validation failure for {bad:?}"
            );
        }
    }

    #[test]
    fn detects_login_urls_case_insensitively() {
        assert!(is_login_url(
            "https://www.tiktok.com/login?redirect_url=..."
        ));
        assert!(is_login_url("https://WWW.TIKTOK.COM/LOGIN"));
        assert!(!is_login_url("https://www.tiktok.com/messages?lang=en"));
    }

    #[test]
    fn classifies_transient_navigation_errors() {
        assert!(is_transient_nav_error(&anyhow!(
            "JS evaluation error: Execution context was destroyed."
        )));
        assert!(is_transient_nav_error(&anyhow!(
            "CDP error: Cannot find context with specified id"
        )));
        assert!(!is_transient_nav_error(&anyhow!(
            "SyntaxError: unexpected token"
        )));
    }

    // The tests below drive a real headless browser against tests/mock_inbox.html. They are skipped
    // on a machine without Chrome, Edge, Chromium or Brave.

    const ALICE: &str = "0:1:100:201";
    const BOB: &str = "0:1:100:202";
    const CARA: &str = "0:1:100:203";

    struct TempDirGuard(std::path::PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct Mock {
        browser: BrowserSession,
        /// `(cid, uid)` of the chat that was opened by URL before the batch
        preload: Option<(&'static str, &'static str)>,
        _dir: TempDirGuard,
    }

    impl Mock {
        async fn open(name: &str, setup: &str) -> Option<Self> {
            if let Err(err) = crate::cdp::find_browser(None) {
                eprintln!("skipped: {err}");
                return None;
            }
            let dir = std::env::temp_dir().join(format!("ts_mock_{name}_{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let page = dir.join("inbox.html");
            std::fs::write(&page, include_str!("../tests/mock_inbox.html")).unwrap();
            let profile = dir.join("profile");
            #[cfg(unix)]
            {
                // What a killed browser leaves behind in a profile that came from another computer
                std::fs::create_dir_all(&profile).unwrap();
                let lock = profile.join("SingletonLock");
                let _ = std::os::unix::fs::symlink("some-other-host-4242", lock);
            }
            let mut browser = BrowserSession::launch(&profile, true, None, false)
                .await
                .unwrap();
            let url = format!(
                "file:///{}",
                page.display()
                    .to_string()
                    .replace('\\', "/")
                    .trim_start_matches('/')
            );
            browser.navigate(&url).await.unwrap();
            for _ in 0..100 {
                let ready = browser
                    .eval_json(
                        "document.readyState === 'complete' && typeof addChat === 'function'",
                    )
                    .await;
                if matches!(ready, Ok(serde_json::Value::Bool(true))) {
                    break;
                }
                sleep(Duration::from_millis(50)).await;
            }
            browser
                .eval_json(&format!("{setup}; true"))
                .await
                .expect("mock setup");
            Some(Self {
                browser,
                preload: None,
                _dir: TempDirGuard(dir),
            })
        }

        async fn send(
            &mut self,
            targets: &[(&str, Option<Recheck>)],
            time_left: u64,
        ) -> (Result<BatchRunResponse>, Vec<(usize, Vec<String>)>) {
            let specs: Vec<_> = targets
                .iter()
                .enumerate()
                .map(|(idx, (cid, recheck))| BatchTargetSpec {
                    idx,
                    cid: cid.to_string(),
                    message: "🔥".into(),
                    recheck: recheck.clone(),
                })
                .collect();
            let mut sending = Vec::new();
            let res = run_sidebar_batch(
                &mut self.browser,
                &specs,
                self.preload.map(|p| p.0),
                self.preload.map(|p| p.1),
                0,
                300,
                true,
                2,
                Duration::from_secs(time_left),
                &mut |idx, anchors| {
                    sending.push((idx, anchors));
                    Ok(())
                },
            )
            .await;
            (res, sending)
        }

        async fn sends(&mut self, cid: &str) -> u64 {
            let js = format!("chats['{cid}'].sends");
            self.browser.eval_json(&js).await.unwrap().as_u64().unwrap()
        }

        async fn close(self) {
            self.browser.close(false).await;
            drop(self._dir);
        }
    }

    fn statuses(res: &Result<BatchRunResponse>) -> Vec<&str> {
        let results = &res.as_ref().expect("batch result").results;
        results.iter().map(|r| r.status.as_str()).collect()
    }

    #[tokio::test]
    async fn batch_tells_sent_rejected_and_unconfirmed_apart() {
        let setup = format!(
            "addChat('{ALICE}', 'Alice'); addChat('{BOB}', 'Bob', {{ behaviour: 'rejected' }}); \
             addChat('{CARA}', 'Cara', {{ behaviour: 'vanish' }})"
        );
        let Some(mut mock) = Mock::open("status", &setup).await else {
            return;
        };
        let (res, sending) = mock
            .send(&[(ALICE, None), (BOB, None), (CARA, None)], 90)
            .await;
        assert_eq!(statuses(&res), ["ok", "failed", "unconfirmed"]);
        // Every click was reported, with the IDs of the messages that were there before it
        assert_eq!(sending.iter().map(|s| s.0).collect::<Vec<_>>(), [0, 1, 2]);
        assert!(sending.iter().all(|s| s.1.len() == 3));
        mock.close().await;
    }

    #[tokio::test]
    async fn captcha_after_sending_leaves_messages_unconfirmed_not_failed() {
        let setup = format!(
            "addChat('{ALICE}', 'Alice'); addChat('{BOB}', 'Bob', {{ behaviour: 'captcha' }}); \
             addChat('{CARA}', 'Cara')"
        );
        let Some(mut mock) = Mock::open("captcha", &setup).await else {
            return;
        };
        let (res, sending) = mock
            .send(&[(ALICE, None), (BOB, None), (CARA, None)], 90)
            .await;
        assert_eq!(
            statuses(&res),
            ["unconfirmed", "unconfirmed", "auth_required"]
        );
        assert!(res.unwrap().auth_blocked);
        assert_eq!(sending.len(), 2);
        assert_eq!(mock.sends(CARA).await, 0);
        mock.close().await;
    }

    #[tokio::test]
    async fn sends_stay_on_record_when_the_page_reloads_half_way() {
        let setup = format!(
            "addChat('{ALICE}', 'Alice'); addChat('{BOB}', 'Bob', {{ behaviour: 'reload' }}); \
             addChat('{CARA}', 'Cara', {{ openDelay: 1000 }})"
        );
        let Some(mut mock) = Mock::open("reload", &setup).await else {
            return;
        };
        let (res, sending) = mock
            .send(&[(ALICE, None), (BOB, None), (CARA, None)], 90)
            .await;
        assert!(res.is_err());
        assert_eq!(sending.iter().map(|s| s.0).collect::<Vec<_>>(), [0, 1]);
        mock.close().await;
    }

    #[tokio::test]
    async fn recheck_resends_only_when_the_earlier_message_is_missing() {
        let recheck = |anchor: &str| {
            Some(Recheck {
                message: "🔥".into(),
                anchors: vec![anchor.to_string()],
            })
        };
        // Per chat the first three messages are older history, and the third one is the anchor
        let setup = format!(
            "addChat('{ALICE}', 'Alice'); addMessage('{ALICE}', '🔥'); \
             addChat('{BOB}', 'Bob'); addMessage('{BOB}', 'you there?', false); \
             addChat('{CARA}', 'Cara'); addMessage('{CARA}', '🔥', false)"
        );
        let Some(mut mock) = Mock::open("recheck", &setup).await else {
            return;
        };
        let mut anchors = Vec::new();
        for cid in [ALICE, BOB, CARA] {
            let js = format!("'dom:' + chats['{cid}'].messages[2].id");
            let v = mock.browser.eval_json(&js).await.unwrap();
            anchors.push(v.as_str().unwrap().to_string());
        }
        let (res, sending) = mock
            .send(
                &[
                    (ALICE, recheck(&anchors[0])),
                    (BOB, recheck(&anchors[1])),
                    (CARA, recheck(&anchors[2])),
                ],
                90,
            )
            .await;
        // Alice has it, Bob does not, and Cara only has the friend's own 🔥
        assert_eq!(statuses(&res), ["ok", "ok", "unconfirmed"]);
        assert_eq!(sending.len(), 1);
        assert_eq!(mock.sends(ALICE).await, 0);
        assert_eq!(mock.sends(BOB).await, 1);
        assert_eq!(mock.sends(CARA).await, 0);

        // Line breaks inside the message don't get in the way
        let js = format!("addMessage('{ALICE}', 'Hi!\\nstreak time'); true");
        mock.browser.eval_json(&js).await.unwrap();
        let multiline = Some(Recheck {
            message: "Hi!\nstreak time".into(),
            anchors: vec![anchors[0].clone()],
        });
        let (res, _) = mock.send(&[(ALICE, multiline)], 90).await;
        assert_eq!(statuses(&res), ["ok"]);
        assert_eq!(mock.sends(ALICE).await, 0);

        // No usable anchor means no way to tell, so nothing is sent
        let lost = Some(Recheck {
            message: "🔥".into(),
            anchors: vec!["dom:7999999999999999999".into()],
        });
        let (res, sending) = mock.send(&[(BOB, lost)], 90).await;
        assert_eq!(statuses(&res), ["unconfirmed"]);
        assert!(sending.is_empty());
        mock.close().await;
    }

    #[tokio::test]
    async fn old_history_loading_late_is_not_taken_for_the_new_message() {
        let setup = format!(
            "addChat('{ALICE}', 'Alice', {{ behaviour: 'stuck', historyDelay: 2000 }}); \
             addChat('{BOB}', 'Bob', {{ behaviour: 'vanish', historyDelay: 6000 }})"
        );
        let Some(mut mock) = Mock::open("late", &setup).await else {
            return;
        };
        let (res, _) = mock.send(&[(ALICE, None), (BOB, None)], 120).await;
        // Both chats hold yesterday's identical 🔥, which must not count as today's, and stuck Alice
        // must only be clicked once (never double-sent on retry).
        assert_eq!(statuses(&res), ["unconfirmed", "unconfirmed"]);
        assert_eq!(mock.sends(ALICE).await, 1);
        mock.close().await;
    }

    #[tokio::test]
    async fn same_nickname_waits_for_the_right_chat() {
        let setup = format!(
            "addChat('{ALICE}', 'Alex'); addChat('{BOB}', 'Alex', {{ openDelay: 700 }}); show('{ALICE}')"
        );
        let Some(mut mock) = Mock::open("nick", &setup).await else {
            return;
        };
        let (res, _) = mock.send(&[(BOB, None)], 90).await;
        assert_eq!(statuses(&res), ["ok"]);
        assert_eq!(mock.sends(ALICE).await, 0);
        assert_eq!(mock.sends(BOB).await, 1);
        mock.close().await;
    }

    #[tokio::test]
    async fn fiber_uuid_anchors_work_without_dom_message_ids() {
        // Mirrors live TikTok Web: no data-message-id attribute, UUIDs stored at React fiber depth 7-10
        let setup = format!(
            "addChat('{ALICE}', 'Alice', {{ fiberUuid: true }}); \
             addChat('{BOB}', 'Bob', {{ fiberUuid: true }}); \
             addChat('{CARA}', 'Cara', {{ fiberUuid: true }})"
        );
        let Some(mut mock) = Mock::open("fiber_uuid", &setup).await else {
            return;
        };
        let (res, sending) = mock.send(&[(ALICE, None)], 90).await;
        assert_eq!(statuses(&res), ["ok"]);
        assert_eq!(sending.len(), 1);
        assert_eq!(sending[0].1.len(), 3);
        assert!(sending[0].1.iter().all(|k| k.starts_with("rk:")));

        // Simulate unconfirmed earlier sends with UUID anchors across Alice (present), Bob (absent), Cara (friend's 🔥)
        let js = format!(
            "addMessage('{ALICE}', '🔥'); \
             addMessage('{BOB}', 'hey', false); \
             addMessage('{CARA}', '🔥', false); true"
        );
        mock.browser.eval_json(&js).await.unwrap();
        let mut anchors = Vec::new();
        for cid in [ALICE, BOB, CARA] {
            let q = format!("'rk:' + chats['{cid}'].messages[2].id");
            let v = mock.browser.eval_json(&q).await.unwrap();
            anchors.push(v.as_str().unwrap().to_string());
        }
        let mk = |a: &str| {
            Some(Recheck {
                message: "🔥".into(),
                anchors: vec![a.to_string()],
            })
        };
        let (res, sending) = mock
            .send(
                &[
                    (ALICE, mk(&anchors[0])),
                    (BOB, mk(&anchors[1])),
                    (CARA, mk(&anchors[2])),
                ],
                90,
            )
            .await;
        assert_eq!(statuses(&res), ["ok", "ok", "unconfirmed"]);
        assert_eq!(sending.len(), 1);
        assert_eq!(mock.sends(ALICE).await, 1); // only the first send, recheck did not resend
        assert_eq!(mock.sends(BOB).await, 1);
        assert_eq!(mock.sends(CARA).await, 0);
        mock.close().await;
    }

    #[tokio::test]
    async fn first_row_auto_open_ignores_nickname_in_other_chat_preview() {
        let setup = format!(
            "addChat('{ALICE}', 'P GROUP'); \
             addChat('{BOB}', 'Bob', {{ preview: 'see you in P GROUP later' }}); \
             show('{ALICE}'); \
             window.waited = []; \
             const realTimeout = window.setTimeout; \
             window.setTimeout = (f, ms) => realTimeout(() => {{ waited.push(ms); f(); }}, ms)"
        );
        let Some(mut mock) = Mock::open("preview_twin", &setup).await else {
            return;
        };
        let (res, _) = mock.send(&[(ALICE, None)], 90).await;
        assert_eq!(statuses(&res), ["ok"]);
        // Looks at which waits ran out, not at the clock, because a busy CI machine is slow by itself
        let js = "waited.filter((ms) => ms === 1500 || ms === 5000).length";
        let stalls = mock.browser.eval_json(js).await.unwrap();
        assert_eq!(
            stalls, 0,
            "should not wait for the pane to change when no other row has the same nickname"
        );
        mock.close().await;
    }

    #[tokio::test]
    async fn preloaded_friend_missing_from_the_sidebar_is_not_mistaken_for_a_namesake() {
        // Alice was opened by URL and has no sidebar row. Bob has the same nickname and the top row.
        let setup = format!(
            "addChat('{BOB}', 'Alex', {{ openDelay: 300 }}); addChat('{ALICE}', 'Alex'); \
             document.querySelector('[data-conversation-id=\"{ALICE}\"]').remove(); show('{ALICE}')"
        );
        let Some(mut mock) = Mock::open("namesake", &setup).await else {
            return;
        };
        mock.preload = Some((ALICE, "201"));
        let (res, _) = mock.send(&[(ALICE, None), (BOB, None)], 90).await;
        assert_eq!(mock.sends(ALICE).await, 0);
        assert_eq!(mock.sends(BOB).await, 1);
        assert_eq!(statuses(&res), ["not_in_sidebar", "ok"]);
        mock.close().await;
    }

    #[tokio::test]
    async fn slow_chat_opens_on_retry_and_is_not_mixed_up_with_the_previous_one() {
        let setup = format!(
            "addChat('{ALICE}', 'Alice'); addChat('{BOB}', 'Bob', {{ openDelay: 6200 }}); \
             addChat('{CARA}', 'Cara', {{ openDelay: 60000 }})"
        );
        let Some(mut mock) = Mock::open("slow", &setup).await else {
            return;
        };
        let (res, sending) = mock
            .send(&[(ALICE, None), (BOB, None), (CARA, None)], 120)
            .await;
        assert_eq!(statuses(&res)[0], "ok");
        assert_ne!(statuses(&res)[1], "failed");
        assert_eq!(statuses(&res)[2], "failed");
        assert_eq!(sending.iter().map(|s| s.0).collect::<Vec<_>>(), [0, 1]);
        mock.close().await;
    }

    #[tokio::test]
    async fn newest_message_without_an_id_is_never_taken_for_the_new_one() {
        // Alice's newest 🔥 has no ID at all, Bob's only has the key of a container around the list
        let setup = format!(
            "addChat('{ALICE}', 'Alice', {{ behaviour: 'vanish' }}); \
             addMessage('{ALICE}', '🔥', true, {{ noId: true }}); \
             addChat('{BOB}', 'Bob', {{ empty: true }}); \
             addMessage('{BOB}', '🔥', true, {{ containerKey: '7000000000000000999' }})"
        );
        let Some(mut mock) = Mock::open("no_id", &setup).await else {
            return;
        };
        let (res, sending) = mock.send(&[(ALICE, None), (BOB, None)], 90).await;
        assert_eq!(statuses(&res), ["unconfirmed", "ok"]);
        // Nothing to go by in a later run, so nothing may be stored either
        assert!(sending.iter().all(|s| s.1.is_empty()), "{sending:?}");
        mock.close().await;
    }

    #[tokio::test]
    async fn chat_that_is_already_open_but_slow_to_load_works_on_retry() {
        let setup = format!(
            "addChat('{ALICE}', 'Alice'); show('{ALICE}'); \
             const box = document.querySelector('[contenteditable]'); \
             box.removeAttribute('contenteditable'); \
             setTimeout(() => box.setAttribute('contenteditable', 'true'), 8000)"
        );
        let Some(mut mock) = Mock::open("slow_open", &setup).await else {
            return;
        };
        let (res, _) = mock.send(&[(ALICE, None)], 90).await;
        assert_eq!(statuses(&res), ["ok"]);
        assert_eq!(mock.sends(ALICE).await, 1);
        mock.close().await;
    }

    #[tokio::test]
    async fn pass2_verifies_previous_chat_when_later_target_fails_to_switch() {
        let setup = format!(
            "addChat('{ALICE}', 'Alice'); addChat('{CARA}', 'Cara', {{ openDelay: 60000 }})"
        );
        let Some(mut mock) = Mock::open("pass2_reopen", &setup).await else {
            return;
        };
        let (res, _) = mock.send(&[(ALICE, None), (CARA, None)], 90).await;
        assert_eq!(statuses(&res), ["ok", "failed"]);
        mock.close().await;
    }

    #[tokio::test]
    async fn non_first_row_namesake_timeout_never_sends_to_wrong_chat() {
        let setup = format!(
            "addChat('{ALICE}', 'Alex'); addChat('{BOB}', 'Alex', {{ openDelay: 60000 }}); show('{ALICE}')"
        );
        let Some(mut mock) = Mock::open("namesake_timeout", &setup).await else {
            return;
        };
        let (res, _) = mock.send(&[(BOB, None)], 90).await;
        assert_eq!(statuses(&res), ["failed"]);
        assert_eq!(mock.sends(ALICE).await, 0);
        assert_eq!(mock.sends(BOB).await, 0);
        mock.close().await;
    }

    #[tokio::test]
    async fn wrapper_fail_icon_and_friend_emoji_are_not_falsely_confirmed() {
        let setup = format!(
            "addChat('{ALICE}', 'Alice'); \
             addMessage('{ALICE}', '🔥', true, {{ failed: true, wrapFail: true }}); \
             addChat('{BOB}', 'Bob', {{ behaviour: 'vanish', friendReply: '🔥' }})"
        );
        let Some(mut mock) = Mock::open("wrap_and_friend", &setup).await else {
            return;
        };
        let q = format!("'dom:' + chats['{ALICE}'].messages[2].id");
        let anchor = mock
            .browser
            .eval_json(&q)
            .await
            .unwrap()
            .as_str()
            .unwrap()
            .to_string();
        let rc = Some(Recheck {
            message: "🔥".into(),
            anchors: vec![anchor],
        });
        let (res, _) = mock.send(&[(ALICE, rc), (BOB, None)], 90).await;
        // Alice's earlier message had a wrapper-level fail icon -> treated as absent & resent ok.
        // Bob's send vanished while friend replied 🔥 -> must NOT confirm friend's 🔥 as ours.
        assert_eq!(statuses(&res), ["ok", "unconfirmed"]);
        assert_eq!(mock.sends(ALICE).await, 1);
        mock.close().await;
    }

    #[tokio::test]
    async fn on_sending_error_aborts_before_clicking_send() {
        let setup = format!("addChat('{ALICE}', 'Alice')");
        let Some(mut mock) = Mock::open("on_send_err", &setup).await else {
            return;
        };
        let specs = vec![BatchTargetSpec {
            idx: 0,
            cid: ALICE.into(),
            message: "🔥".into(),
            recheck: None,
        }];
        let res = run_sidebar_batch(
            &mut mock.browser,
            &specs,
            None,
            None,
            0,
            300,
            true,
            1,
            Duration::from_secs(30),
            &mut |_, _| Err(anyhow!("disk full")),
        )
        .await;
        assert!(res.is_err());
        assert_eq!(mock.sends(ALICE).await, 0);
        mock.close().await;
    }

    #[tokio::test]
    async fn earlier_message_that_loads_after_the_cached_history_is_not_sent_again() {
        let setup = format!(
            "addChat('{ALICE}', 'Alice'); addMessage('{ALICE}', '🔥', true, {{ syncDelay: 1200 }})"
        );
        let Some(mut mock) = Mock::open("late_sync", &setup).await else {
            return;
        };
        let q = format!("'dom:' + chats['{ALICE}'].messages[2].id");
        let anchor = mock.browser.eval_json(&q).await.unwrap();
        let rc = Some(Recheck {
            message: "🔥".into(),
            anchors: vec![anchor.as_str().unwrap().to_string()],
        });
        let (res, _) = mock.send(&[(ALICE, rc)], 60).await;
        assert_eq!(statuses(&res), ["ok"]);
        assert_eq!(mock.sends(ALICE).await, 0);
        mock.close().await;
    }

    #[tokio::test]
    async fn preloaded_chat_is_used_when_tiktok_drops_the_url_parameter() {
        // Bob was opened by URL, sits below Alice, and clicking his row changes nothing
        let setup = format!("addChat('{ALICE}', 'Alice'); addChat('{BOB}', 'Bob'); show('{BOB}')");
        let Some(mut mock) = Mock::open("preload_url", &setup).await else {
            return;
        };
        mock.preload = Some((BOB, "202"));
        let (res, _) = mock.send(&[(BOB, None)], 60).await;
        assert_eq!(statuses(&res), ["ok"]);
        assert_eq!(mock.sends(BOB).await, 1);
        mock.close().await;
    }

    #[tokio::test]
    async fn lost_message_is_not_confirmed_by_a_chat_that_opened_late() {
        // Alice's message disappears, then Bob's chat with his own 🔥 only opens after all retries
        let setup = format!(
            "addChat('{ALICE}', 'Alice', {{ behaviour: 'vanish' }}); addMessage('{ALICE}', 'hey', false); \
             addChat('{BOB}', 'Bob', {{ openDelay: 12650 }})"
        );
        let Some(mut mock) = Mock::open("late_other", &setup).await else {
            return;
        };
        let (res, _) = mock.send(&[(ALICE, None), (BOB, None)], 90).await;
        assert_eq!(statuses(&res), ["unconfirmed", "failed"]);
        mock.close().await;
    }
}
