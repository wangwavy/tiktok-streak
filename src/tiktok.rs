use crate::cdp::BrowserSession;
use crate::config::{Target, is_valid_numeric_id};
use crate::log::Logger;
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
    /// Lower case without the @. Only a group has none.
    pub handle: Option<String>,
    /// What the title of a group in the open chat can be, if it is not the one in the inbox
    pub titles: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recheck: Option<Recheck>,
}

#[derive(Debug, Deserialize)]
pub struct BatchItemResult {
    pub idx: usize,
    /// "ok" | "not_in_sidebar" | "not_opened" | "auth_required" | "failed" (not sent, safe to retry)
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
    __SHARED_DOM_HELPERS__
    let emptySince = 0;
    const check = () => {
        const href = window.location.href || '';
        if (href.toLowerCase().includes('tiktok.com/login')) {
            return { href, captcha: false, count: 0, emptyInbox: false };
        }
        if (!href.toLowerCase().includes('tiktok.com/messages')) {
            return null;
        }
        if (hasVisibleCaptcha()) return { href, captcha: true, count: 0, emptyInbox: false };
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

fn inbox_ready_js(timeout_ms: u128) -> String {
    INBOX_READY_OBSERVER_JS
        .replace("__SHARED_DOM_HELPERS__", SHARED_DOM_HELPERS)
        .replace("__INBOX_TIMEOUT_MS__", &timeout_ms.to_string())
}

/// JS helpers for every script that looks at the messages page.
const SHARED_DOM_HELPERS: &str = r#"
const sleep = (ms) => new Promise(r => setTimeout(r, ms));
// Repeated spaces can come back from the page as one space or as no-break ones, and a blank line as
// two or three line breaks
const norm = (s) => (s || '').replace(/\r\n/g, '\n').replace(/[\u200B-\u200D\uFEFF]/g, '').replace(/[^\S\n]+/g, ' ').replace(/ ?\n[ \n]*/g, '\n').trim();
const readEditorText = (ed, multiline) => norm(ed ? ((multiline ? ed.innerText : ed.textContent) || ed.textContent || '') : '');
// An emoji can come back as a picture, which has its text in `alt`
const readItemText = (el, multiline) => {
    if (!el) return '';
    if (el.querySelector('img[alt]:not([alt=""])')) {
        const from = el.cloneNode(true);
        for (const img of from.querySelectorAll('img[alt]:not([alt=""])')) img.replaceWith(img.alt);
        // innerText needs a page layout to know about lines, and a copy has none
        for (const br of from.querySelectorAll('br')) br.replaceWith('\n');
        if (multiline) {
            for (const blk of from.querySelectorAll('div, p, li')) blk.prepend('\n');
        }
        return norm(from.textContent);
    }
    return norm((multiline ? el.innerText : el.textContent) || '');
};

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

// Name in a sidebar row, or '' while it loads
const rowName = (row) => (row?.querySelector('[data-e2e="dm-new-conversation-nickname"], [class*="InfoNickname"], [class*="Nickname"]')?.textContent || '').trim();
const conversationRows = () => [...document.querySelectorAll('[data-conversation-id]')];
// Nobody else has the handle, so it tells whose chat is open. A group has none.
const handleOf = (header) => header.slice(header.lastIndexOf('|') + 1).replace(/^@/, '').toLowerCase();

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

// The same for a message whose text is not known. Dates and notices are in the middle.
const isOnOwnSide = (item, list) => {
    const l = list.getBoundingClientRect();
    const middle = l.left + l.width * 0.55;
    const walker = document.createTreeWalker(item, NodeFilter.SHOW_TEXT | NodeFilter.SHOW_ELEMENT);
    for (let node = walker.nextNode(); node; node = walker.nextNode()) {
        const isText = node.nodeType === Node.TEXT_NODE;
        if (isText ? !node.data.trim() : !['IMG', 'VIDEO', 'CANVAS'].includes(node.tagName)) continue;
        const range = document.createRange();
        range.selectNode(node);
        const r = range.getBoundingClientRect();
        if (r.width > 0 && r.left + r.width / 2 > middle) return true;
    }
    return false;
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
    await waitUntil(document.body, () => {
        const l = findMsgList();
        return l && matches().some(el => !isRejectedItem(el, l, true) && isOwnMessage(el, l, snippet, multiline));
    }, 3000);
    const list = findMsgList();
    if (!list || !itemsAfterAnchor()) return 'unknown';
    // Only a clear sign of failure allows a resend. Something red can also be a reaction.
    const found = matches().filter(el => !isRejectedItem(el, list, true));
    if (found.length === 0) {
        // Something else of ours after the anchor can be the message in another form
        return itemsAfterAnchor().some(el => isOnOwnSide(el, list) && !isRejectedItem(el, list, true)) ? 'unknown' : 'absent';
    }
    return found.some(el => !isRejectedItem(el, list) && isOwnMessage(el, list, snippet, multiline)) ? 'sent' : 'unknown';
};

const isRedCssColor = (val) => {
    if (!val || val === 'none' || val === 'transparent') return false;
    const m = val.match(/rgba?\(\s*(\d+)\s*,\s*(\d+)\s*,\s*(\d+)(?:\s*,\s*([\d.]+))?\s*\)/i);
    if (!m) return false;
    const r = Number(m[1]), g = Number(m[2]), b = Number(m[3]);
    const a = m[4] === undefined ? 1 : Number(m[4]);
    return a > 0.2 && r >= 180 && g <= 95 && b <= 105;
};

const hasFailIcon = (container, clearOnly) => {
    if (!container) return false;
    const explicit = container.querySelector(
        '[data-e2e*="fail"], [data-e2e*="error"], [data-e2e*="resend"], [data-e2e*="retry"], [class*="Failed"], [class*="SendFail"], [aria-label*="resend" i], [aria-label*="failed" i]'
    );
    if (explicit || clearOnly) return !!explicit;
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

const isRejectedItem = (el, list, clearOnly = false) => {
    if (!el) return false;
    if (hasFailIcon(el, clearOnly)) return true;
    // Check immediate single-message wrapper only (never a multi-message group container)
    const parent = el.parentElement;
    return !!(parent && parent !== list && parent.querySelectorAll('[data-e2e="dm-new-chat-item"]').length === 1 && hasFailIcon(parent, clearOnly));
};

const verifyCurrentChat = (message, baseline, sentKey) => {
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
        // TikTok can also show its notice right after a message that did arrive
        if (checkPrivacyBlock()) {
            return { ok: false, terminal: false, error: 'TikTok shows that this chat takes no more messages' };
        }
        return {
            ok: false,
            terminal: false,
            error: `No new matching message appeared in chat history after send (items=${items.length}, base=${baseline.count})`
        };
    }
    if (isRejectedItem(matched, list, true)) {
        return { ok: false, terminal: true, error: 'TikTok rejected the message (failure icon shown)' };
    }
    // Something red can also be a reaction, so it must not lead to a second message
    if (isRejectedItem(matched, list)) {
        return { ok: false, terminal: false, error: 'The message has something red next to it, which can mean that TikTok rejected it' };
    }
    if (navigator.onLine === false) {
        return { ok: false, terminal: false, error: 'The internet connection is gone' };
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

// `isOpen` tells whether the right chat is still open. One that was clicked earlier and loads late can
// take over the pane at any moment, so look again after every wait.
// `onSending` gets the baseline and has to finish before send is clicked
const pasteAndSubmit = async (message, isOpen, onSending) => {
    const otherChat = { ok: false, terminal: false, notClicked: true, error: 'Another chat opened before sending' };
    if (checkPrivacyBlock()) {
        return { ok: false, terminal: true, error: 'Message blocked by TikTok privacy settings' };
    }
    const input = findEditor();
    if (!input) {
        return { ok: false, terminal: false, error: 'Message input not found' };
    }
    // An empty list is usually history that is still loading, and a baseline needs that history
    await waitUntil(document.body, () => !!findMsgList()?.querySelector('[data-e2e="dm-new-chat-item"]'), 6000);
    if (!isOpen()) return otherChat;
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
                if (!isOpen()) return otherChat;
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
            if (!isOpen()) return otherChat;
            const nowExisting = readEditorText(findEditor(), multiline);
            insertExec(nowExisting.length > 0);
            await waitUntil(bottomRoot, () => readEditorText(findEditor(), multiline) === expectedNorm, 200);
        }
    }

    if (!isOpen()) return otherChat;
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

    if (!isOpen()) return otherChat;
    if (sendBtn && !sendBtn.isConnected) return otherChat;
    if (!sendBtn) {
        const edPre = findEditor();
        if (!edPre || !edPre.isConnected || readEditorText(edPre, multiline) !== expectedNorm) return otherChat;
    }
    if (onSending) await onSending(baseline);
    if (!isOpen()) return otherChat;
    // A pane that was drawn anew has another button
    if (sendBtn && !sendBtn.isConnected) return otherChat;
    let activeEditor = input;
    if (sendBtn) {
        if (typeof sendBtn.click === 'function') {
            sendBtn.click();
        } else {
            sendBtn.dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true }));
        }
    } else {
        activeEditor = findEditor();
        if (!activeEditor || !activeEditor.isConnected || readEditorText(activeEditor, multiline) !== expectedNorm) {
            return otherChat;
        }
        activeEditor.dispatchEvent(new KeyboardEvent('keydown', {
            key: 'Enter', code: 'Enter', keyCode: 13, which: 13, bubbles: true, cancelable: true
        }));
    }

    const cleared = await waitUntil(bottomRoot, () => {
        const ed = findEditor();
        return !ed || !activeEditor.isConnected || readEditorText(ed, false).length === 0;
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
                const m = href.match(/\/@([^/?#]+)/);
                return m ? m[1] : null;
            })()"#,
        )
        .await?;
    Ok(v.as_str().map(printable).filter(|s| !s.is_empty()))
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
        let js = inbox_ready_js(js_timeout_ms);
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
                Logger::show(&format!(
                    "  [inbox] Ready ({}).",
                    if count > 0 {
                        format!("{count} rows visible")
                    } else {
                        "empty inbox".to_string()
                    }
                ));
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
    let v = browser.eval_json(&inbox_ready_js(2500)).await?;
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
    pacing_ms: u64,
    settle_ms: u64,
    verify_delivery: bool,
    max_retries: u8,
    time_left: Duration,
    on_sending: &mut dyn FnMut(usize, Vec<String>) -> Result<()>,
) -> Result<BatchRunResponse> {
    let specs_json = serde_json::to_string(specs)?;
    let verify_flag = if verify_delivery { "true" } else { "false" };
    let unknown_json = serde_json::to_string(EARLIER_SEND_UNKNOWN)?;

    // Size the batch timeout from config bounds and stay strictly within `time_left` so JS
    // deadlines always finish cleanly before the outer `tokio::time::timeout` drops the browser.
    let pacing_secs = pacing_ms.div_ceil(1000);
    let settle_secs = settle_ms.div_ceil(1000);
    let recheck_secs = specs.iter().filter(|s| s.recheck.is_some()).count() as u64 * 8;
    let estimated_secs = 25
        + settle_secs
        + recheck_secs
        + (specs.len() as u64) * (4 + pacing_secs + (max_retries as u64) * 3);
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
            const pacingMs = {pacing_ms};
            const settleMs = {settle_ms};
            const doVerify = {verify_flag};
            const maxRetries = {max_retries};
            const dispatchDeadline = performance.now() + {dispatch_deadline_ms};
            const verifyDeadline = performance.now() + {verify_deadline_ms};
            let currentActiveCid = ''; // the chat that was opened last, if it did open
            let pendingSwitch = null;
            const lateCids = new Set(); // chats that did not open in time and can still do so

            const specOf = new Map(specs.map(s => [s.cid, {{ ...s, handle: (s.handle || '').toLowerCase() }}]));
            const isGroup = (cid) => !cid.includes(':');
            const titleOf = (header) => header.slice(0, header.lastIndexOf('|')).trim().toLowerCase();
            const openedTitles = new Map(); // title of every group that was open
            // Names of all rows so far, because a row that scrolls out of the list is removed
            const seenNames = new Map();
            const seenCids = new Set();
            let sawWholeList = false;
            const batchStart = performance.now(); // a row without a name by 5 s has none
            const noteNames = () => {{
                for (const r of conversationRows()) {{
                    const cid = r.getAttribute('data-conversation-id');
                    seenCids.add(cid);
                    const n = rowName(r);
                    if (n) seenNames.set(cid, n.toLowerCase());
                }}
            }};
            noteNames();

            // A group can have its member count in the title
            const withoutCount = (title) => title.replace(/\s*[(（]\d+[)）]$/, '');
            // Whether the title can be that of another chat
            const isTitleOfOther = (cid, title) =>
                [...seenNames, ...openedTitles].some(([c, name]) => c !== cid && (name === title || withoutCount(name) === withoutCount(title))) ||
                (seenCids.size > seenNames.size && performance.now() - batchStart < 5000);

            // Whether the open chat is certainly the one with `cid`. For a friend only the handle proves
            // that, because anyone can have the same name. A group has none, so there the title has to
            // be the name of this group and of no other chat.
            const isOpenChat = (cid, header = readHeader()) => {{
                const spec = specOf.get(cid);
                if (!isGroup(cid)) return !!spec.handle && handleOf(header) === spec.handle;
                const title = titleOf(header);
                if (!title || handleOf(header)) return false;
                noteNames();
                if (isTitleOfOther(cid, title)) return false;
                const names = [seenNames.get(cid), openedTitles.get(cid), ...spec.titles.map(t => t.trim().toLowerCase())];
                return names.some(name => name && (name === title || withoutCount(name) === withoutCount(title)));
            }};

            const findRowByCid = async (cid, deadline = dispatchDeadline) => {{
                const sel = `[data-conversation-id="${{CSS.escape(cid)}}"]`;
                let el = document.querySelector(sel);
                if (el) return el;
                // The list was searched to its end for somebody else already
                if (sawWholeList && !seenCids.has(cid)) return null;

                let scroller = findScroller();
                // Wait briefly in case IM store is still streaming initial rows into the sidebar
                const waitRoot = scroller || document.body;
                const initWait = Math.max(0, Math.min(1500, deadline - performance.now()));
                if (initWait > 0) {{
                    await waitUntil(
                        waitRoot,
                        () => {{
                            const found = document.querySelector(sel);
                            if (found) return found;
                            const s = findScroller();
                            return (s && s.scrollHeight > s.clientHeight + 10) ? s : null;
                        }},
                        initWait
                    );
                }}
                el = document.querySelector(sel);
                if (el) return el;

                scroller = findScroller();
                if (!scroller) return null;
                scroller.scrollTop = 0;
                const topWait = Math.max(0, Math.min(120, deadline - performance.now()));
                if (topWait > 0) {{
                    el = await waitUntil(scroller, () => document.querySelector(sel), topWait);
                    if (el) return el;
                }}

                const stepPx = Math.max(200, Math.floor(scroller.clientHeight * 0.7));
                for (let step = 0; step < 50; step++) {{
                    if (performance.now() >= deadline) return null;
                    noteNames();
                    const prevTop = scroller.scrollTop;
                    const prevHeight = scroller.scrollHeight;
                    scroller.scrollTop += stepPx;
                    const stepWait = Math.max(50, Math.min(140, deadline - performance.now()));
                    el = await waitUntil(scroller, () => document.querySelector(sel), stepWait);
                    if (el) return el;
                    if (scroller.scrollTop <= prevTop) {{
                        // Wait once for lazy-loaded older sidebar page before giving up
                        const growWait = Math.max(0, Math.min(1200, deadline - performance.now()));
                        if (growWait <= 0) return null;
                        const grew = await waitUntil(
                            scroller,
                            () => document.querySelector(sel) || scroller.scrollHeight > prevHeight + 20,
                            growWait
                        );
                        el = document.querySelector(sel);
                        if (el) return el;
                        if (!grew) break;
                    }}
                }}
                noteNames();
                sawWholeList = true;
                return null;
            }};

            const clickRow = (wrap) => {{
                const clickable =
                    wrap.querySelector('[data-e2e="dm-new-conversation-item"]') ||
                    wrap.closest('[data-e2e="dm-new-conversation-item"]') ||
                    wrap;
                const rect = clickable.getBoundingClientRect();
                if (rect.top < 0 || rect.bottom > window.innerHeight) {{
                    clickable.scrollIntoView({{ block: 'center' }});
                }}
                clickable.click();
            }};

            // What the next chat has to differ from
            const readPane = () => {{
                const items = findMsgList()?.querySelectorAll('[data-e2e="dm-new-chat-item"]') || [];
                const lastNode = [...items].at(-1) || null;
                return {{ prevHeader: readHeader(), lastNode, lastKey: getItemKey(lastNode) }};
            }};

            // The title of a group can be another one than in the inbox. This is the open one, if it is
            // not the title of another chat and no group is late that it could belong to.
            const unknownTitle = (cid) => {{
                const title = titleOf(readHeader());
                const isLate = [...lateCids].some(c => c !== cid && isGroup(c));
                return isGroup(cid) && !handleOf(readHeader()) && !isLate && !isTitleOfOther(cid, title) ? title : '';
            }};

            // A group could have opened by itself, and then its title doesn't come back when another
            // chat is opened in between. That chat has to be a friend who gets a message anyway.
            const comesBack = async (cid, title, deadline = dispatchDeadline) => {{
                let tries = 0;
                // One who has another handle now, or no account any more, must not be the only one tried
                const lateLast = [...specs].sort((a, b) => lateCids.has(a.cid) - lateCids.has(b.cid));
                for (const {{ cid: friend, handle }} of lateLast) {{
                    if (!handle || tries >= 2 || performance.now() >= deadline) continue;
                    const row = await findRowByCid(friend, deadline);
                    if (!row) continue;
                    tries++;
                    clickRow(row);
                    const fWait = Math.max(0, Math.min(3000, deadline - performance.now()));
                    if (fWait <= 0 || !(await waitUntil(document.body, () => isOpenChat(friend), fWait))) {{
                        lateCids.add(friend);
                        continue;
                    }}
                    const wrap = await findRowByCid(cid, deadline);
                    if (!wrap) return false;
                    Object.assign(pendingSwitch, readPane(), {{ prevWasGroup: false }});
                    clickRow(wrap);
                    const gWait = Math.max(0, Math.min(6000, deadline - performance.now()));
                    if (gWait <= 0 || !(await waitUntil(document.body, () => !isOpenChat(friend) && unknownTitle(cid), gWait))) return false;
                    return unknownTitle(cid) === title;
                }}
                return false;
            }};

            const openByCid = async (cid, maxWaitMs = 6000, scrollDeadline = dispatchDeadline) => {{
                const wrap = await findRowByCid(cid, scrollDeadline);
                if (!wrap) return {{ found: false, header: '', blocked: '', switchFailed: false }};

                // After a timeout the chat may have opened late, so a retry compares with the pane as
                // it was before the first click
                if (pendingSwitch?.cid !== cid) {{
                    pendingSwitch = {{ cid, prevWasGroup: !!currentActiveCid && isGroup(currentActiveCid), ...readPane() }};
                }}
                // The messages from before the click can get new nodes while the next ones load
                const isListed = (key) => STABLE_ID_RE.test(key) &&
                    [...(findMsgList()?.querySelectorAll('[data-e2e="dm-new-chat-item"]') || [])].some(el => getItemKey(el) === key);
                clickRow(wrap);
                currentActiveCid = '';

                const certain = () => {{
                    const {{ prevHeader, prevWasGroup, lastNode, lastKey }} = pendingSwitch;
                    const header = readHeader();
                    const blocked = checkPrivacyBlock();
                    if (!isOpenChat(cid) || (!findEditor() && !blocked)) return null;
                    // The title can change before the messages do, unless only the handle was still
                    // loading before the click. Names that load later can show that it was open before.
                    const sameChat = isOpenChat(cid, prevHeader)
                        || (!prevWasGroup && !handleOf(prevHeader) && !isGroup(cid) && ['', titleOf(header)].includes(titleOf(prevHeader)));
                    if (!sameChat && lastNode && (lastNode.isConnected || isListed(lastKey))) return null;
                    return {{ header, blocked }};
                }};

                const switchDeadline = performance.now() + Math.max(400, Math.min(6000, maxWaitMs));
                let switched = null;
                while (!switched) {{
                    const left = switchDeadline - performance.now();
                    if (left <= 0) break;
                    // Wake right at the 5 s unnamed-row cutoff so a group doesn't sleep the whole 6 s
                    const unnamedLeft = seenCids.size > seenNames.size ? (batchStart + 5020 - performance.now()) : left;
                    const stepWait = unnamedLeft > 0 && unnamedLeft < left ? unnamedLeft : left;
                    await waitUntil(document.body, () => certain() || unknownTitle(cid), stepWait);
                    const title = unknownTitle(cid);
                    switched = certain();
                    if (switched) break;
                    if (!title) {{
                        if (stepWait < left) continue;
                        break;
                    }}
                    const settleWait = Math.max(0, Math.min(1000, switchDeadline - performance.now()));
                    if (settleWait > 0 && await waitUntil(document.body, () => certain() || unknownTitle(cid) !== title, settleWait)) continue;
                    if (await comesBack(cid, title, scrollDeadline)) {{
                        openedTitles.set(cid, title);
                        switched = await waitUntil(document.body, certain, 1000);
                    }}
                    break;
                }}
                if (!switched) {{
                    lateCids.add(cid);
                    const title = titleOf(readHeader());
                    let error = 'The chat did not open in time, so nothing was sent';
                    if (isGroup(cid) && title && !handleOf(readHeader())) {{
                        error = isTitleOfOther(cid, title)
                            ? `There is more than one chat with the name "${{title}}", so nothing was sent to this group`
                            : `Could not tell if the open chat "${{title}}" is this group, so nothing was sent. If it is, use that as its label`;
                    }}
                    return {{ found: true, header: '', blocked: '', switchFailed: true, error }};
                }}
                lateCids.delete(cid);
                currentActiveCid = cid;
                if (isGroup(cid)) openedTitles.set(cid, titleOf(switched.header));
                pendingSwitch = null;
                return {{ found: true, ...switched, switchFailed: false }};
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
                let notOpened = false;
                let savedBaseline = null;
                let savedSentKey = '';
                let recheck = spec.recheck || null;
                let recheckResult = '';
                let clicked = false;

                // Duplicate guard: true if a click of this run did send the message after all, going
                // only by strictly newer messages than before the click
                const alreadyArrived = () => {{
                    if (!isOpenChat(spec.cid)) return false;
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
                        lastErr = opened.error;
                        notOpened = !isGroup(spec.cid);
                        continue;
                    }}
                    notOpened = false;
                    lastHeader = opened.header;
                    if (opened.blocked) {{
                        lastErr = 'Message blocked by TikTok privacy settings';
                        break;
                    }}

                    if (recheck) {{
                        recheckResult = await recheckSent(recheck);
                        // Another chat may have taken over the pane during recheck (showing its
                        // own messages as 'sent' or leaving stale DOM as 'absent'): treat as
                        // 'unknown' and stop so we never discard `recheck` or send blind.
                        if (!isOpenChat(spec.cid)) {{
                            recheckResult = 'unknown';
                            currentActiveCid = '';
                            break;
                        }}
                        if (recheckResult !== 'absent') break;
                        recheck = null;
                    }}

                    const sendRes = await pasteAndSubmit(
                        spec.message,
                        () => isOpenChat(spec.cid),
                        (baseline) => {{ clicked = true; return reportSending(spec.idx, stableAnchors(baseline)); }}
                    );
                    if (sendRes.baseline && !(savedBaseline && savedBaseline.count > 0)) savedBaseline = sendRes.baseline;
                    if (sendRes.ok) {{
                        savedSentKey = sendRes.sentKey || '';
                        attemptOk = true;
                        break;
                    }}
                    lastErr = sendRes.error || 'Dispatch failed';
                    if (sendRes.notClicked) {{
                        clicked = false;
                        currentActiveCid = '';
                    }}
                    if (sendRes.terminal || clicked) break;
                }}
                if (!attemptOk && !clicked && isAuthBlocked()) {{
                    const errMsg = hasVisibleCaptcha()
                        ? 'TikTok CAPTCHA/verification shown — run `tiktok-streak login`'
                        : 'TikTok login required';
                    outMap.set(spec.idx, {{
                        idx: spec.idx, status: 'auth_required', header: lastHeader, error: errMsg,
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
                        idx: spec.idx, status: clicked ? 'unconfirmed' : (notOpened ? 'not_opened' : 'failed'),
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
                        const otherChatOpen = () => !isOpenChat(d.spec.cid);
                        if (currentActiveCid !== d.spec.cid || otherChatOpen()) {{
                            const openBudget = Math.max(400, verifyDeadline - performance.now() - 800);
                            const opened = await openByCid(d.spec.cid, openBudget, verifyDeadline);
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

                        // The messages can take longer than the chat
                        const historyWait = Math.min(6000, verifyDeadline - performance.now() - 1500);
                        await waitUntil(document.body, () => !!findMsgList()?.querySelector('[data-e2e="dm-new-chat-item"]'), Math.max(0, historyWait));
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

/// Compact DOM helpers needed only to check whether a fallback DM chat is open and ready
/// (~1.2 KiB instead of the full 22 KiB `SHARED_DOM_HELPERS`).
const FALLBACK_READY_HELPERS: &str = r#"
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
        if (txt.includes('verify to continue') || txt.includes('drag the slider to fit the puzzle')) return true;
    }
    return false;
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
    for (const n of document.querySelectorAll('[data-e2e="dm-warning"], [data-e2e*="privacy"], [class*="Privacy"], [class*="CannotSend"]')) {
        if (n.closest('[data-e2e="dm-new-chat-item"]')) continue;
        const txt = (n.innerText || '').toLowerCase();
        const hit = phrases.find(p => txt.includes(p));
        if (hit) return hit;
    }
    return '';
};
const readHeader = () => {
    const uid = document.querySelector('[data-e2e="chat-uniqueid"]')?.textContent?.trim() || '';
    const nick = document.querySelector('[data-e2e="dm-new-chat-nickname"]')?.textContent?.trim() || '';
    return `${nick}|${uid}`;
};
const handleOf = (header) => header.slice(header.lastIndexOf('|') + 1).replace(/^@/, '').toLowerCase();
const findEditor = () =>
    document.querySelector('[data-e2e="message-input-area"] [contenteditable="true"]') ||
    document.querySelector('[class*="DraftEditor-editorContainer"] [contenteditable="true"]') ||
    document.querySelector('div[contenteditable="true"][role="textbox"]') ||
    document.querySelector('div[contenteditable="true"]');
const findMsgList = () =>
    document.querySelector('[data-e2e="dm-new-message-list"]') ||
    document.querySelector('[data-e2e="message-list"]');
"#;

/// Single-CDP-call MutationObserver wait for `try_uid_fallback` (replaces 45ms polling).
fn fallback_ready_observer_js(
    known_handle: Option<&str>,
    long_enough_ms: u64,
    with_yourself: bool,
    not_theirs: &[String],
    timeout_ms: u128,
) -> String {
    let known =
        serde_json::Value::from(known_handle.unwrap_or_default().to_lowercase()).to_string();
    let skip_json = serde_json::to_string(not_theirs).unwrap_or_else(|_| "[]".into());
    let allow_self = if with_yourself { "true" } else { "false" };
    format!(
        r#"(new Promise((resolve) => {{
            if (window.__tsNavMarker === 1) return resolve({{ ready: false, navPending: true }});
            {FALLBACK_READY_HELPERS}
            const known = {known};
            const longEnough = {long_enough_ms};
            const allowSelf = {allow_self};
            const notTheirs = new Set({skip_json});
            let done = false;
            let obs = null;
            let tick = null;
            let timer = null;
            const finish = (val) => {{
                if (done) return;
                done = true;
                if (obs) obs.disconnect();
                if (tick) clearInterval(tick);
                if (timer) clearTimeout(timer);
                resolve(val);
            }};
            const snapshot = () => {{
                const href = window.location.href || '';
                const header = readHeader();
                const handle = handleOf(header);
                const isOpen = !!handle && handle === known;
                const privacyBlocked = isOpen && !!checkPrivacyBlock();
                const hasList = !!findMsgList();
                if (window.__tsShown?.handle !== handle) window.__tsShown = {{ handle, since: performance.now() }};
                const shown_ms = Math.round(performance.now() - window.__tsShown.since);
                const me = (document.querySelector('[data-e2e="nav-profile"]')?.getAttribute('href')?.match(/\/@([^/?#]+)/)?.[1] || '').toLowerCase();
                return {{
                    ready: isOpen && hasList && (!!findEditor() || privacyBlocked),
                    handle: hasList ? handle : '',
                    shown_ms,
                    me,
                    href,
                    captcha: hasVisibleCaptcha(),
                    privacyBlocked
                }};
            }};
            const check = () => {{
                const s = snapshot();
                if (s.href.toLowerCase().includes('tiktok.com/login') || s.captcha || s.privacyBlocked || s.ready) {{
                    return finish(s);
                }}
                if (s.handle && s.shown_ms >= longEnough && (allowSelf || (s.me && s.me !== s.handle)) && !notTheirs.has(s.handle)) {{
                    return finish(s);
                }}
            }};
            check();
            if (done) return;
            const root = document.body || document.documentElement;
            if (root) {{
                obs = new MutationObserver(check);
                obs.observe(root, {{
                    childList: true,
                    subtree: true,
                    characterData: true,
                    attributes: true,
                    attributeFilter: ['style', 'class', 'hidden', 'contenteditable', 'data-e2e']
                }});
            }}
            tick = setInterval(check, 200);
            timer = setTimeout(() => finish({{ ...snapshot(), timedOut: true }}), {timeout_ms});
        }}))"#
    )
}

/// Fallback path for DM targets not currently present in the inbox sidebar (navigates via immutable `u=<uid>`).
/// `handle` is what is known of the friend's handle. If the chat shows another one, TikTok is asked
/// whose it is, and `handle` gets it if it is this friend's.
/// Once send was clicked in any attempt, a later failure (page timeout, CAPTCHA, text still in the box)
/// doesn't prove that the message stayed behind, so that is reported as submitted but unverified.
#[allow(clippy::too_many_arguments)]
pub async fn send_dm_via_uid_fallback(
    browser: &mut BrowserSession,
    target: &Target,
    handle: &mut Option<String>,
    message: &str,
    recheck: Option<&Recheck>,
    settle_ms: u64,
    verify_delivery: bool,
    max_retries: u8,
    verbose: bool,
    deadline: Instant,
    on_sending: &mut dyn FnMut(Vec<String>) -> Result<()>,
) -> Result<(DispatchOutcome, Option<VerifyOutcome>)> {
    let mut clicked = false;
    let (mut dispatch, mut verify) = try_uid_fallback(
        browser,
        target,
        handle,
        message,
        recheck,
        settle_ms,
        verify_delivery,
        max_retries,
        verbose,
        deadline,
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
    handle: &mut Option<String>,
    message: &str,
    recheck: Option<&Recheck>,
    settle_ms: u64,
    verify_delivery: bool,
    max_retries: u8,
    verbose: bool,
    deadline: Instant,
    on_sending: &mut dyn FnMut(Vec<String>) -> Result<()>,
    clicked_once: &mut bool,
) -> Result<(DispatchOutcome, Option<VerifyOutcome>)> {
    // Without `user_id` there are the IDs of both people in the conversation ID, and one is your own
    let uids: Vec<&str> = match (target.user_id.as_deref(), target.conversation_id.as_deref()) {
        (Some(uid), _) => vec![uid],
        (None, Some(cid)) => cid.split(':').skip(2).collect(),
        _ => vec![],
    };
    if uids.is_empty() || !uids.iter().all(|uid| is_valid_numeric_id(uid)) {
        return Err(anyhow!("Target {} has no valid user_id", target.label));
    }
    let with_yourself = target.user_id.is_some() || uids.first() == uids.last();
    let mut not_theirs: Vec<String> = Vec::new();

    let mut recheck = recheck.cloned();
    let mut last_result = (
        DispatchOutcome {
            submitted: false,
            error: Some("No time left in this run".into()),
            auth_required: false,
        },
        None,
    );

    // Sending and checking takes up to this long once the chat is open
    let recheck_extra_ms = if recheck.is_some() { 6_000 } else { 0 };
    let send_time = Duration::from_millis(
        settle_ms
            .saturating_add(15_000)
            .saturating_add(recheck_extra_ms),
    );
    // One friend whose chat never opens must not use up the time of the others
    let deadline = deadline.min(Instant::now() + send_time + Duration::from_secs(45));
    let mut attempts = usize::from(max_retries).max(uids.len());
    let mut attempt = 0;
    let mut next_uid = uids.iter().cycle();
    let mut uid = next_uid.next().unwrap_or(&"");
    while attempt < attempts {
        attempt += 1;
        let wait = Duration::from_secs(15).min(
            deadline
                .saturating_duration_since(Instant::now())
                .saturating_sub(send_time),
        );
        if wait < Duration::from_secs(5) {
            break;
        }
        if attempt > 1 {
            sleep(Duration::from_millis(500)).await;
        }
        let _ = browser.eval_json("window.__tsNavMarker = 1; true").await;
        let url = format!("https://www.tiktok.com/messages?lang=en&u={uid}");
        if verbose {
            Logger::show(&format!(
                "  [fallback] Navigating directly to {url} (attempt {attempt})"
            ));
        }
        browser.navigate(&url).await?;

        let long_enough = if handle.is_some() { 6000 } else { 1500 };
        let ready_by = Instant::now() + wait;
        let mut ready = false;
        let mut shown = None;
        while Instant::now() < ready_by {
            let rem = ready_by.saturating_duration_since(Instant::now());
            let js_timeout_ms = rem.max(Duration::from_millis(200)).as_millis();
            let eval_wait = Duration::from_millis(js_timeout_ms.min(u64::MAX as u128) as u64)
                .saturating_add(Duration::from_secs(2));
            let poll_js = fallback_ready_observer_js(
                handle.as_deref(),
                long_enough,
                with_yourself,
                &not_theirs,
                js_timeout_ms,
            );
            match browser.eval_json_with_timeout(&poll_js, eval_wait).await {
                Ok(v) => {
                    if v.get("navPending")
                        .and_then(|x| x.as_bool())
                        .unwrap_or(false)
                    {
                        sleep(Duration::from_millis(35)).await;
                        continue;
                    }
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
                    // Another handle than the known one is usually a chat that TikTok opened first
                    let other = v["handle"].as_str().unwrap_or_default();
                    // With both IDs of a conversation your own account fits too, so it has to be known
                    let me = v["me"].as_str().unwrap_or_default();
                    if !other.is_empty()
                        && v["shown_ms"].as_u64().unwrap_or(0) >= long_enough
                        && (with_yourself || (!me.is_empty() && me != other))
                        && !not_theirs.iter().any(|h| h == other)
                    {
                        shown = Some(other.to_string());
                        break;
                    }
                    if v.get("timedOut").and_then(|x| x.as_bool()).unwrap_or(false) {
                        break;
                    }
                }
                Err(err) if is_transient_nav_error(&err) => {
                    sleep(Duration::from_millis(35)).await;
                }
                Err(err) => return Err(err),
            }
        }

        if let Some(other) = shown {
            // One more try for every chat that turns out to be somebody else's
            attempts = attempts.min(4) + 1;
            let resolve_deadline = deadline.min(Instant::now() + Duration::from_secs(12));
            match resolve_handle_by(browser, &other, resolve_deadline).await {
                Ok(user) if user.uid.as_deref().is_some_and(|id| uids.contains(&id)) => {
                    *handle = Some(other);
                    continue;
                }
                Ok(_) => {
                    last_result.0.error = Some(format!(
                        "The chat of @{other} opened instead, so nothing was sent"
                    ));
                    not_theirs.push(other);
                }
                Err(err) => {
                    last_result.0.error = Some(format!("Could not tell whose chat is open: {err}"));
                    not_theirs.push(other);
                }
            }
            uid = next_uid.next().unwrap_or(uid);
            continue;
        }
        if !ready {
            let error = if handle.is_some() {
                format!("The chat did not open via u={uid}")
            } else {
                "Could not tell whose chat is open, so nothing was sent. Run `tiktok-streak add @handle` once with the handle of this friend".into()
            };
            last_result = (
                DispatchOutcome {
                    submitted: false,
                    error: Some(error),
                    auth_required: false,
                },
                None,
            );
            uid = next_uid.next().unwrap_or(uid);
            continue;
        }
        let handle_lower = handle.as_deref().unwrap_or_default().to_lowercase();
        let handle_json = serde_json::to_string(&handle_lower)?;

        // Recheck first if an earlier attempt/run left an unconfirmed send; short-circuit before sending.
        if let Some(rc) = recheck.as_ref() {
            let recheck_json = serde_json::to_string(rc)?;
            let rc_wait = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(10));
            if rc_wait < Duration::from_secs(2) {
                return Ok((
                    DispatchOutcome {
                        submitted: true,
                        error: None,
                        auth_required: false,
                    },
                    Some(VerifyOutcome {
                        verified: false,
                        rejected: false,
                        error: Some(EARLIER_SEND_UNKNOWN.into()),
                    }),
                ));
            }
            let look = browser
                .eval_json_with_timeout(
                    &format!(
                        r#"(async () => {{
                        {SHARED_DOM_HELPERS}
                        const found = await recheckSent({recheck_json});
                        if (handleOf(readHeader()) !== {handle_json}) return 'unknown';
                        return found;
                    }})()"#
                    ),
                    rc_wait,
                )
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
                    const isOpen = () => handleOf(readHeader()) === {handle_json};
                    let clicked = false;
                    const res = await pasteAndSubmit({msg_json}, isOpen, (baseline) => {{
                        clicked = true;
                        return reportSending(stableAnchors(baseline));
                    }});
                    if (res.notClicked) clicked = false;
                    if (!res.ok) return {{ submitted: false, clicked, auth_required: false, terminal: !!res.terminal, error: res.error || 'Dispatch failed', verified: false }};
                    await sleep({settle_ms});
                    if (!{verify_flag}) return {{ submitted: true, clicked: true, auth_required: false, terminal: true, error: '', verified: true }};
                    if ((window.location.href || '').toLowerCase().includes('tiktok.com/login') || hasVisibleCaptcha()) {{
                        return {{ submitted: true, clicked: true, auth_required: true, terminal: true, error: 'TikTok auth or CAPTCHA required', verified: false }};
                    }}
                    const v = await waitAndVerifyCurrentChat({msg_json}, res.baseline || {{ count: 0, lastKey: '', lastKeys: [], sig: '' }}, res.sentKey || '', 1200);
                    if (!isOpen()) return {{ submitted: true, clicked: true, auth_required: false, terminal: true, error: 'Another chat opened during verification', verified: false }};
                    return {{ submitted: true, clicked: true, auth_required: false, terminal: true, error: v.error || '', verified: v.ok, rejected: !v.ok && v.terminal }};
                }})().then(
                    (res) => {{ fb.done = res; wake(); }},
                    (err) => {{ fb.error = String((err && err.stack) || err); wake(); }}
                );
                return true;
            }})()"#
        );

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining < Duration::from_secs(2) {
            return Ok(last_result);
        }
        let eval_timeout = Duration::from_millis(settle_ms.saturating_add(15_000)).min(remaining);
        let fb_deadline = Instant::now() + eval_timeout;
        browser
            .eval_json_with_timeout(&start_js, eval_timeout)
            .await?;

        let clicked_before = *clicked_once;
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
        *clicked_once = clicked_before || clicked;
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

/// Picks the group that `name` (or its conversation ID) means from the inbox.
pub fn find_group<'a>(rows: &'a [ConversationRow], name: &str) -> Result<&'a ConversationRow> {
    let q = name.trim().to_lowercase();
    if q.is_empty() {
        return Err(anyhow!("Group name cannot be empty."));
    }
    let groups = || rows.iter().filter(|r| r.is_group);
    if let Some(by_id) = groups().find(|r| r.cid == q) {
        return Ok(by_id);
    }
    let mut matches: Vec<_> = groups().filter(|r| r.nick.to_lowercase() == q).collect();
    if matches.is_empty() {
        matches = groups()
            .filter(|r| r.nick.to_lowercase().contains(&q))
            .collect();
    }
    match matches[..] {
        [] => Err(anyhow!(
            "Group matching {name:?} not found in inbox. Run `tiktok-streak list` to inspect names."
        )),
        [only] => Ok(only),
        _ => {
            let names = matches
                .iter()
                .map(|r| format!("\"{}\" ({})", r.nick, r.cid))
                .collect::<Vec<_>>()
                .join(", ");
            Err(anyhow!(
                "Multiple groups matched {name:?}: {names}. Pass the exact group name, or the ID in brackets."
            ))
        }
    }
}

/// The conversation with `uid` in the inbox, if there is one yet. `is_me` tells whether that is the
/// signed-in account, or `None` if that could not be read.
pub fn find_dm(rows: &[ConversationRow], uid: &str, is_me: Option<bool>) -> Result<Option<String>> {
    // A conversation ID holds the IDs of both people, so your own is in every one and only the chat
    // with yourself has it twice
    let times = |r: &ConversationRow| r.cid.split(':').skip(2).filter(|part| *part == uid).count();
    let dms = || rows.iter().filter(|r| !r.is_group && r.cid.contains(':'));
    let with_uid = dms().filter(|r| times(r) > 0).count();
    if is_me == Some(true) || with_uid > 1 {
        let own = dms().find(|r| times(r) > 1).ok_or_else(|| {
            anyhow!("That is your own account. To use it for a test, first open a chat with yourself on TikTok.")
        })?;
        return Ok(Some(own.cid.clone()));
    }
    if is_me.is_none() && with_uid == dms().count() && with_uid > 0 {
        return Err(anyhow!(
            "Could not read which account is signed in, so this chat could be one of somebody else. Try again."
        ));
    }
    Ok(dms().find(|r| times(r) > 0).map(|r| r.cid.clone()))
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
    let mut rows: Vec<ConversationRow> = serde_json::from_value(val)?;
    for row in &mut rows {
        row.cid = printable(&row.cid);
        row.nick = printable(&row.nick);
    }
    Ok(rows)
}

/// People choose their names themselves, and in a terminal some characters are commands.
fn printable(name: &str) -> String {
    name.chars().filter(|c| !c.is_control()).collect()
}

pub async fn resolve_handle(
    browser: &mut BrowserSession,
    raw_handle: &str,
) -> Result<ResolvedUser> {
    resolve_handle_by(
        browser,
        raw_handle,
        Instant::now() + Duration::from_secs(12),
    )
    .await
}

async fn resolve_handle_by(
    browser: &mut BrowserSession,
    raw_handle: &str,
    deadline: Instant,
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
            const href = (window.location.href || '').toLowerCase();
            if (href.includes('tiktok.com/login')) return {{ failed: 'TikTok login required' }};
            const el = document.getElementById('__UNIVERSAL_DATA_FOR_REHYDRATION__');
            if (!el || !el.textContent) return null;
            try {{
                const json = JSON.parse(el.textContent);
                const detail = json?.__DEFAULT_SCOPE__?.['webapp.user-detail'];
                const u = detail?.userInfo?.user;
                if (!u || !u.id) {{
                    // Private accounts return statusCode 10222 while still populating userInfo.user;
                    // only fail fast when TikTok returned a non-zero status with no user record.
                    if (detail && typeof detail.statusCode === 'number' && detail.statusCode !== 0) {{
                        return {{ failed: `TikTok user @${{{handle_json}}} not found (status ${{detail.statusCode}})` }};
                    }}
                    return null;
                }}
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

    while Instant::now() < deadline {
        let rem = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(500));
        match browser.eval_json_with_timeout(&poll_js, rem).await {
            Ok(val) if !val.is_null() => {
                if let Some(reason) = val.get("failed").and_then(|v| v.as_str()) {
                    return Err(anyhow!("{reason}"));
                }
                let mut user: ResolvedUser = serde_json::from_value(val)?;
                user.nickname = user.nickname.as_deref().map(printable);
                return Ok(user);
            }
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
        assert_eq!(validate_tiktok_handle("@sunny_06").unwrap(), "sunny_06");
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
    const GYM: &str = "7000000000000000009";
    const RUN: &str = "7000000000000000010";

    struct TempDirGuard(std::path::PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct Mock {
        browser: BrowserSession,
        url: String,
        /// What the config has as the handle of a chat
        handle_of: fn(&str) -> Option<String>,
        label: Option<String>,
        _dir: TempDirGuard,
    }

    impl Mock {
        async fn open(name: &str, setup: &str) -> Option<Self> {
            if let Err(err) = crate::cdp::find_browser(None) {
                assert!(std::env::var_os("CI").is_none(), "no browser to test with");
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
            let page = page.display().to_string().replace('\\', "/");
            let url = format!("file:///{}", page.trim_start_matches('/'));
            Self::load(&mut browser, &url, setup).await;
            Some(Self {
                browser,
                url,
                handle_of: real_handle,
                label: None,
                _dir: TempDirGuard(dir),
            })
        }

        async fn load(browser: &mut BrowserSession, url: &str, setup: &str) {
            browser.navigate(url).await.unwrap();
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
                    handle: (self.handle_of)(cid),
                    titles: self.label.iter().cloned().collect(),
                    recheck: recheck.clone(),
                })
                .collect();
            let mut sending = Vec::new();
            let res = run_sidebar_batch(
                &mut self.browser,
                &specs,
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

    fn real_handle(cid: &str) -> Option<String> {
        Some(cid.rsplit_once(':')?.1.to_string())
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
        assert_eq!(statuses(&res)[2], "not_opened");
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
        assert_eq!(statuses(&res), ["ok", "not_opened"]);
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
        assert_eq!(statuses(&res), ["not_opened"]);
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
            handle: real_handle(ALICE),
            titles: vec![],
            recheck: None,
        }];
        let res = run_sidebar_batch(
            &mut mock.browser,
            &specs,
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
        assert_eq!(statuses(&res), ["unconfirmed", "not_opened"]);
        mock.close().await;
    }

    fn row(cid: &str, nick: &str) -> ConversationRow {
        ConversationRow {
            cid: cid.into(),
            nick: nick.into(),
            is_group: !cid.contains(':'),
        }
    }

    #[test]
    fn two_groups_with_the_same_name_are_never_guessed_between() {
        let rows = [row("111", "Gym"), row("222", "gym"), row("333", "Gym bros")];
        let err = find_group(&rows, "Gym").unwrap_err().to_string();
        assert!(err.contains("111") && err.contains("222"), "{err}");
        // The ID from that message picks one
        assert_eq!(find_group(&rows, "222").unwrap().cid, "222");
        assert_eq!(find_group(&rows, "gym bros").unwrap().cid, "333");
        assert_eq!(find_group(&rows, "bros").unwrap().cid, "333");
        assert!(find_group(&rows, "chess").is_err());
    }

    #[test]
    fn your_own_account_is_not_matched_to_some_friends_chat() {
        // Your own ID is in every conversation ID
        let rows = [row(ALICE, "Alice"), row(BOB, "Bob"), row("100", "Group")];
        assert!(find_dm(&rows, "100", Some(true)).is_err());
        assert!(find_dm(&rows, "100", None).is_err());
        assert!(find_dm(&rows[..1], "100", None).is_err());
        let dm = |uid| find_dm(&rows, uid, Some(false)).unwrap();
        assert_eq!(dm("202").as_deref(), Some(BOB));
        assert_eq!(dm("999"), None);
        // A chat with yourself is the one to use for tests
        let own = [row(ALICE, "Alice"), row("0:1:100:100", "Me")];
        for is_me in [Some(true), None] {
            let cid = find_dm(&own, "100", is_me).unwrap();
            assert_eq!(cid.as_deref(), Some("0:1:100:100"));
        }
    }

    #[tokio::test]
    async fn a_chat_that_opens_late_never_gets_the_next_friends_message() {
        // Alice's chat gives up loading, then takes over the pane while Bob's history still loads
        let setup = format!(
            "addChat('{ALICE}', 'Alice', {{ openDelay: 13600 }}); \
             addChat('{BOB}', 'Bob', {{ historyDelay: 2500 }})"
        );
        let Some(mut mock) = Mock::open("late_takeover", &setup).await else {
            return;
        };
        let (res, _) = mock.send(&[(ALICE, None), (BOB, None)], 90).await;
        assert_eq!(mock.sends(ALICE).await, 0);
        assert_eq!(mock.sends(BOB).await, 1);
        assert_eq!(statuses(&res), ["not_opened", "ok"]);
        mock.close().await;
    }

    #[tokio::test]
    async fn a_chat_that_opens_right_before_the_click_gets_nothing() {
        let setup = format!(
            "addChat('{ALICE}', 'Alice'); addChat('{BOB}', 'Bob'); \
             document.addEventListener('input', () => setTimeout(() => {{ \
                 if (open !== '{BOB}' || window.flipped) return; \
                 window.flipped = true; show('{ALICE}'); \
                 document.querySelector('[contenteditable]').textContent = '🔥'; \
             }}, 0), true)"
        );
        let Some(mut mock) = Mock::open("flip", &setup).await else {
            return;
        };
        let (res, _) = mock.send(&[(BOB, None)], 90).await;
        assert_eq!(mock.sends(ALICE).await, 0);
        assert_eq!(mock.sends(BOB).await, 1);
        assert_eq!(statuses(&res), ["ok"]);
        mock.close().await;
    }

    #[tokio::test]
    async fn uid_fallback_is_only_ready_for_the_right_handle() {
        // TikTok shows Alice, the top chat, although the address asks for Bob
        let setup = format!(
            "addChat('{ALICE}', 'Alex'); addChat('{BOB}', 'Alex'); addChat('{GYM}', 'Alex'); show('{ALICE}'); \
             history.replaceState(null, '', '?u=202'); \
             document.querySelector('[data-conversation-id=\"{BOB}\"]').setAttribute('aria-selected', 'true')"
        );
        let Some(mut mock) = Mock::open("fallback_pane", &setup).await else {
            return;
        };
        for (cid, known, ready, shown) in [
            (ALICE, None, false, "201"),
            (ALICE, Some("202"), false, "201"),
            (GYM, Some("202"), false, ""),
            (GYM, None, false, ""),
            (BOB, None, false, "202"),
            (BOB, Some("202"), true, "202"),
        ] {
            let js = format!("show('{cid}'); true");
            mock.browser.eval_json(&js).await.unwrap();
            let js = fallback_ready_observer_js(known, 6000, false, &[], 20);
            let v = mock.browser.eval_json(&js).await.unwrap();
            assert_eq!(v["ready"], ready, "{cid} {known:?}: {v}");
            assert_eq!(v["handle"], shown, "{cid} {known:?}: {v}");
        }
        // The chat of `handle` counts from when it came up, and not before its messages are there
        for (js, handle) in [
            ("true", "202"),
            (
                "document.querySelector('[data-e2e=\"dm-new-message-list\"]').remove(); true",
                "",
            ),
        ] {
            sleep(Duration::from_millis(300)).await;
            mock.browser.eval_json(js).await.unwrap();
            let v = mock
                .browser
                .eval_json(&fallback_ready_observer_js(None, 6000, false, &[], 20))
                .await
                .unwrap();
            assert!(v["shown_ms"].as_u64().unwrap() >= 300, "{v}");
            assert_eq!(v["handle"], handle, "{v}");
        }
        mock.close().await;
    }

    #[tokio::test]
    async fn message_with_several_spaces_and_a_blank_line_is_sent() {
        let Some(mut mock) = Mock::open("spaces", &format!("addChat('{ALICE}', 'Alice')")).await
        else {
            return;
        };
        let specs = [BatchTargetSpec {
            idx: 0,
            cid: ALICE.into(),
            message: "hi   you  there\n\nbye".into(),
            handle: real_handle(ALICE),
            titles: vec![],
            recheck: None,
        }];
        let left = Duration::from_secs(60);
        let res = run_sidebar_batch(
            &mut mock.browser,
            &specs,
            0,
            300,
            true,
            2,
            left,
            &mut |_, _| Ok(()),
        )
        .await;
        assert_eq!(statuses(&res), ["ok"]);
        assert_eq!(mock.sends(ALICE).await, 1);
        mock.close().await;
    }

    /// Sends to `targets` with `setup` as the inbox. Gives the statuses and how often send was
    /// pressed in the first two chats.
    async fn outcome(
        name: &str,
        setup: &str,
        targets: &[(&str, Option<Recheck>)],
    ) -> Option<(Vec<String>, [u64; 2])> {
        let setup = setup.replace("ALICE", ALICE).replace("BOB", BOB);
        let setup = setup.replace("GYM", GYM).replace("RUN", RUN);
        let mut mock = Mock::open(name, &setup).await?;
        let (res, _) = mock.send(targets, 90).await;
        let statuses = statuses(&res).iter().map(|s| s.to_string()).collect();
        let js = "Object.values(chats).slice(0, 2).map((c) => c.sends)";
        let sends = serde_json::from_value(mock.browser.eval_json(js).await.unwrap()).unwrap();
        mock.close().await;
        Some((statuses, sends))
    }

    #[tokio::test]
    async fn a_late_chat_that_opens_before_the_clicked_one_gets_nothing() {
        let setup = "addChat('ALICE', 'Alice', { openDelay: 12700 }); addChat('BOB', 'Bob', { openDelay: 3000 })";
        let targets = [(ALICE, None), (BOB, None)];
        if let Some((statuses, sends)) = outcome("late_first", setup, &targets).await {
            assert_eq!(sends, [0, 1]);
            assert_eq!(statuses, ["not_opened", "ok"]);
        }
    }

    #[tokio::test]
    async fn the_top_chat_never_gets_the_message_of_the_preloaded_friend() {
        // TikTok shows the top chat first, although the address asks for Bob
        let setup = "addChat('ALICE', 'Alice'); addChat('BOB', 'Bob', { openDelay: 1500 }); \
             history.replaceState(null, '', '?u=202'); setTimeout(() => show('ALICE'), 400)";
        if let Some((statuses, sends)) = outcome("top_first", setup, &[(BOB, None)]).await {
            assert_eq!(sends, [0, 1]);
            assert_eq!(statuses, ["ok"]);
        }
        // The same with two friends who share a name
        let setup = "addChat('ALICE', 'Alex'); addChat('BOB', 'Alex', { openDelay: 1500 }); \
             history.replaceState(null, '', '?u=202'); show('ALICE')";
        if let Some((_, sends)) = outcome("top_twin", setup, &[(BOB, None)]).await {
            assert_eq!(sends, [0, 1]);
        }
    }

    #[tokio::test]
    async fn a_row_marked_as_selected_is_not_taken_for_an_open_chat() {
        let setup = "addChat('ALICE', 'Alice'); addChat('BOB', 'Bob', { openDelay: 9000 }); \
             document.addEventListener('click', (e) => { \
                 const row = e.target.closest('[data-conversation-id]'); if (!row) return; \
                 document.querySelectorAll('[aria-selected]').forEach(x => x.removeAttribute('aria-selected')); \
                 row.setAttribute('aria-selected', 'true'); \
             }, true)";
        let targets = [(ALICE, None), (BOB, None)];
        if let Some((statuses, sends)) = outcome("selected", setup, &targets).await {
            assert_eq!(sends, [1, 1]);
            assert_eq!(statuses[0], "ok");
        }
    }

    #[tokio::test]
    async fn a_group_gets_the_message_only_if_its_title_proves_which_one_it_is() {
        for (name, setup, expected) in [
            (
                "twin_groups",
                "addChat('GYM', 'Gym', { openDelay: 12700 }); addChat('RUN', 'Gym', { openDelay: 3000 })",
                [0, 0],
            ),
            (
                "counts",
                "addChat('GYM', 'Gym', { title: 'Gym (5)' }); addChat('RUN', 'Run', { title: 'Run (12)' })",
                [1, 1],
            ),
            // With another title nothing tells which one it is
            (
                "titles",
                "addChat('GYM', 'Gym', { title: 'The gym', openDelay: 12700 }); addChat('RUN', 'Run', { title: 'Runners', openDelay: 3000 })",
                [0, 0],
            ),
        ] {
            // TikTok opens the top chat by itself
            let setup = format!("{setup}; addChat('ALICE', 'Alice'); show('ALICE')");
            let targets = [(GYM, None), (RUN, None)];
            if let Some((statuses, sends)) = outcome(name, &setup, &targets).await {
                assert_eq!(sends, expected, "{name} {statuses:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_group_with_another_title_is_opened_twice_to_be_certain() {
        // That takes a friend who gets a message anyway
        for (name, setup) in [
            (
                "twice",
                "addChat('GYM', 'Gym', { title: 'The gym' }); addChat('BOB', 'Bob'); show('BOB')",
            ),
            (
                "twice_open",
                "addChat('GYM', 'Gym', { title: 'The gym' }); addChat('BOB', 'Bob'); show('GYM')",
            ),
            (
                "twice_slow",
                "addChat('GYM', 'Gym', { title: 'The gym', openDelay: 2000 }); addChat('BOB', 'Bob', { openDelay: 900 })",
            ),
        ] {
            let targets = [(GYM, None), (BOB, None)];
            if let Some((statuses, sends)) = outcome(name, setup, &targets).await {
                assert_eq!(
                    (sends, statuses),
                    ([1, 1], vec!["ok".into(), "ok".into()]),
                    "{name}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_group_with_another_title_does_not_need_one_certain_friend() {
        // The first friend cannot be recognised, and the other one still can
        let setup = "addChat('GYM', 'Gym', { title: 'The gym' }); addChat('BOB', 'Bob'); \
             addChat('ALICE', 'Alice', { uid: 'new.name' })";
        let targets = [(ALICE, None), (GYM, None), (BOB, None)];
        if let Some((statuses, sends)) = outcome("twice_renamed", setup, &targets).await {
            assert_eq!(statuses, ["not_opened", "ok", "ok"]);
            assert_eq!(sends, [1, 1]);
        }
        // The group is so far down that the rows of the friends are not in the page any more
        let setup = "for (let i = 0; i < 40; i++) addChat(`0:1:100:${500 + i}`, `Old ${i}`); \
             addChat('BOB', 'Bob'); addChat('GYM', 'Gym', { title: 'The gym' }); \
             const side = document.getElementById('side'); \
             const rows = [...side.children].map((el) => { \
                 el.style = 'position: absolute; height: 72px; width: 100%; overflow: hidden'; return el; }); \
             rows.unshift(rows.splice(40, 1)[0]); \
             rows.forEach((el, i) => el.style.top = i * 72 + 'px'); \
             side.insertAdjacentHTML('beforeend', `<p style=\"height: ${rows.length * 72}px; margin: 0\"></p>`); \
             const draw = () => rows.forEach((el) => { \
                 const at = el.style.top.slice(0, -2) - side.scrollTop; \
                 if (at < -200 || at > 900) el.remove(); else if (!el.isConnected) side.append(el); }); \
             draw(); side.addEventListener('scroll', draw)";
        let setup = setup.replace("BOB", BOB).replace("GYM", GYM);
        let Some(mut mock) = Mock::open("twice_far", &setup).await else {
            return;
        };
        let (res, _) = mock.send(&[(GYM, None), (BOB, None)], 90).await;
        assert_eq!(statuses(&res), ["ok", "ok"], "{res:?}");
        assert_eq!([mock.sends(GYM).await, mock.sends(BOB).await], [1, 1]);
        mock.close().await;
    }

    #[tokio::test]
    async fn messages_that_take_two_seconds_to_load_are_still_found() {
        let setup = "addChat('ALICE', 'Alice', { historyDelay: 2000 }); addChat('BOB', 'Bob', { historyDelay: 2000 })";
        let targets = [(ALICE, None), (BOB, None)];
        if let Some((statuses, _)) = outcome("slow_history", setup, &targets).await {
            assert_eq!(statuses, ["ok", "ok"]);
        }
    }

    #[tokio::test]
    async fn the_label_of_a_group_can_be_its_title() {
        let setup = format!("addChat('{GYM}', 'Gym', {{ title: 'The gym' }}); show('{GYM}')");
        let Some(mut mock) = Mock::open("group_label", &setup).await else {
            return;
        };
        for (label, expected) in [("Gym", "failed"), ("The gym", "ok")] {
            mock.label = Some(label.into());
            let (res, _) = mock.send(&[(GYM, None)], 90).await;
            assert_eq!(statuses(&res), [expected], "{label}");
            let error = &res.unwrap().results[0].error;
            assert_eq!(
                error.contains("\"the gym\""),
                expected == "failed",
                "{error}"
            );
        }
        mock.close().await;
    }

    #[tokio::test]
    async fn a_chat_title_that_differs_from_its_row_still_works() {
        // For example a group that shows its member count in the title
        let setup = "addChat('ALICE', 'Alice'); addChat('GYM', 'Gym', { title: 'Gym (5)' })";
        let targets = [(ALICE, None), (GYM, None)];
        if let Some((statuses, sends)) = outcome("title", setup, &targets).await {
            assert_eq!((sends, statuses), ([1, 1], vec!["ok".into(), "ok".into()]));
        }
    }

    #[tokio::test]
    async fn a_notice_after_a_delivered_message_does_not_make_it_unsent() {
        let setup = "addChat('ALICE', 'Alice'); addChat('BOB', 'Bob', { behaviour: 'vanish' }); \
             new MutationObserver(() => { \
                 if (chats[open]?.sends && !document.querySelector('[data-e2e=\"dm-warning\"]')) \
                     document.querySelector('#pane').insertAdjacentHTML('beforeend', \
                         '<p data-e2e=\"dm-warning\">You cannot send more messages until they reply</p>'); \
             }).observe(document.getElementById('pane'), { childList: true, subtree: true })";
        for (cid, expected) in [(ALICE, "ok"), (BOB, "unconfirmed")] {
            if let Some((statuses, _)) = outcome("notice", setup, &[(cid, None)]).await {
                assert_eq!(statuses, [expected]);
            }
        }
    }

    #[tokio::test]
    async fn a_red_icon_alone_never_causes_a_resend() {
        let setup = "addChat('ALICE', 'Alice'); chats['ALICE'].messages[2].id = '7000000000000000555'; \
             addMessage('ALICE', '🔥'); addChat('BOB', 'Bob'); \
             new MutationObserver(() => { \
                 const last = [...document.querySelectorAll('.mine')].at(-1); \
                 if (last && !last.querySelector('svg')) last.insertAdjacentHTML('beforeend', \
                     '<div><svg width=20 height=20><path fill=\"rgb(254,44,85)\" d=\"M0 0h20v20z\"/></svg></div>'); \
             }).observe(document.getElementById('pane'), { childList: true, subtree: true })";
        let recheck = Some(Recheck {
            message: "🔥".into(),
            anchors: vec!["dom:7000000000000000555".into()],
        });
        if let Some((statuses, sends)) = outcome("red", setup, &[(ALICE, recheck)]).await {
            assert_eq!(sends[0], 0);
            assert_eq!(statuses, ["unconfirmed"]);
        }
    }

    #[tokio::test]
    async fn uid_fallback_does_not_start_without_time_to_finish() {
        let Some(mut mock) = Mock::open("fallback_late", &format!("addChat('{ALICE}', 'A')")).await
        else {
            return;
        };
        let target = Target {
            label: "Bob".into(),
            user_id: Some("202".into()),
            conversation_id: None,
            handle: None,
            is_group: false,
            enabled: true,
            message: None,
            days: vec![],
            priority: 0,
        };
        let deadline = Instant::now() + Duration::from_secs(8);
        let (sent, _) = send_dm_via_uid_fallback(
            &mut mock.browser,
            &target,
            &mut None,
            "hi",
            None,
            1000,
            true,
            2,
            false,
            deadline,
            &mut |_| panic!("nothing may be sent"),
        )
        .await
        .unwrap();
        assert!(!sent.submitted);
        assert_eq!(sent.error.as_deref(), Some("No time left in this run"));
        // The page was not left
        let page = mock.browser.eval_json("typeof addChat").await.unwrap();
        assert_eq!(page, "function");
        mock.close().await;
    }

    /// Marks a clicked row as selected at once, before its chat is open, as TikTok does.
    const SELECT_ON_CLICK: &str = "document.addEventListener('click', (e) => { \
         const row = e.target.closest('[data-conversation-id]'); if (!row) return; \
         document.querySelectorAll('[aria-selected]').forEach(x => x.removeAttribute('aria-selected')); \
         row.setAttribute('aria-selected', 'true'); }, true);";

    #[tokio::test]
    async fn a_message_that_is_drawn_anew_does_not_look_like_the_next_chat() {
        // 60 ms after the send Alice's newest message gets a new node, while Bob's chat still loads
        let redraw = "document.addEventListener('click', (e) => { \
             if (!e.target.closest('[data-e2e=\"dm-new-send-btn\"]') || open === 'BOB') return; \
             setTimeout(() => { const last = [...document.querySelectorAll('.mine')].at(-1); \
                 if (open === 'BOB' || !last) return; \
                 const copy = last.cloneNode(true); copy._mockId = last._mockId; last.replaceWith(copy); \
             }, 60); });";
        for (name, chats) in [
            (
                "redraw_twin",
                "addChat('ALICE', 'Alex'); addChat('BOB', 'Alex', { openDelay: 800 })",
            ),
            (
                "redraw_title",
                "addChat('GYM', 'Gym', { title: 'Gym (5)' }); addChat('BOB', 'Bob', { openDelay: 1000 })",
            ),
        ] {
            let first = if name == "redraw_title" { GYM } else { ALICE };
            let targets = [(first, None), (BOB, None)];
            let setup = format!("{redraw} {chats}");
            if let Some((statuses, sends)) = outcome(name, &setup, &targets).await {
                assert_eq!(
                    (sends, statuses),
                    ([1, 1], vec!["ok".into(), "ok".into()]),
                    "{name}"
                );
            }
        }
    }

    #[tokio::test]
    async fn the_top_chat_opening_by_itself_gets_nothing_whatever_is_known_of_its_row() {
        // Alice's chat opens by itself after the click on Bob's row, and Bob's needs 900 ms
        let cases = [
            // her row has left the list
            (
                "auto_scrolled",
                "addChat('ALICE', 'Alice'); addChat('BOB', 'Bob', { openDelay: 900 }); \
                 const t = setInterval(() => { if (!window.__tsBatch) return; clearInterval(t); setTimeout(() => { \
                     document.querySelector('[data-conversation-id=\"ALICE\"]').remove(); show('ALICE'); }, 60); }, 1)",
            ),
            // the names in the rows load later
            (
                "auto_names",
                "addChat('ALICE', ''); addChat('BOB', '', { openDelay: 900 }); \
                 chats['ALICE'].nick = 'Alice'; chats['BOB'].nick = 'Bob'; setTimeout(() => show('ALICE'), 100); \
                 setTimeout(() => document.querySelectorAll('[data-e2e=\"dm-new-conversation-nickname\"]') \
                     .forEach((el, i) => el.textContent = ['Alice', 'Bob'][i]), 300)",
            ),
            // both have the same name
            (
                "auto_twin",
                "addChat('ALICE', 'Alex'); addChat('BOB', 'Alex', { openDelay: 900 }); \
                 setTimeout(() => show('ALICE'), 100)",
            ),
        ];
        for (name, setup) in cases {
            if let Some((statuses, sends)) = outcome(name, setup, &[(BOB, None)]).await {
                assert_eq!((sends, statuses), ([0, 1], vec!["ok".into()]), "{name}");
            }
        }
    }

    #[tokio::test]
    async fn messages_of_the_last_chat_are_not_taken_for_those_of_the_next_one() {
        // Alice's messages get new nodes while Bob's chat loads, and are still there for 400 ms when
        // his name is in the title. Bob's chat ends with yesterday's 🔥, and today's gets lost.
        let setup = "addChat('ALICE', 'Alice'); \
             addChat('BOB', 'Bob', { openDelay: 600, keepsOld: 400, historyDelay: 150, behaviour: 'vanish' }); \
             document.addEventListener('click', (e) => { \
                 if (!e.target.closest('[data-conversation-id=\"BOB\"]')) return; \
                 setTimeout(() => { for (const el of document.querySelectorAll('[data-e2e=\"dm-new-chat-item\"]')) { \
                     const copy = el.cloneNode(true); copy._mockId = el._mockId; el.replaceWith(copy); } }, 200); }, true)";
        let targets = [(ALICE, None), (BOB, None)];
        if let Some((statuses, sends)) = outcome("old_list", setup, &targets).await {
            assert_eq!(sends, [1, 1]);
            assert_eq!(statuses, ["ok", "unconfirmed"]);
        }
    }

    #[tokio::test]
    async fn the_top_group_that_opens_by_itself_late_gets_nothing_meant_for_another_group() {
        // The address opens Alice. Right after her message TikTok opens the top group by itself,
        // whose title is not the name in its row, while the clicked group needs 2.5 s.
        let setup = "addChat('RUN', 'Run', { title: 'Runners' }); addChat('GYM', 'Gym', { openDelay: 2500 }); \
             addChat('ALICE', 'Alice'); show('ALICE'); let sent = 0; \
             document.addEventListener('click', (e) => { \
                 if (e.target.closest('[data-e2e=\"dm-new-send-btn\"]') && !sent++) setTimeout(() => show('RUN'), 600); }, true)";
        let targets = [(ALICE, None), (GYM, None)];
        if let Some((statuses, sends)) = outcome("late_top_group", setup, &targets).await {
            assert_eq!(sends, [0, 1], "{statuses:?}");
            assert_eq!(statuses, ["ok", "ok"]);
        }
    }

    #[tokio::test]
    async fn an_earlier_message_is_not_found_in_a_chat_that_took_over_the_pane() {
        // Alice never got hers. Bob's chat opens while hers is searched, and for a moment the list
        // has her messages and then his, which end with his own 🔥.
        let setup = "addChat('ALICE', 'Alice'); chats['ALICE'].messages[2].id = '7000000000000000555'; \
             addChat('BOB', 'Bob', { keepsOld: 5000 }); \
             document.addEventListener('click', () => setTimeout(() => show('BOB'), 1000), { capture: true, once: true })";
        let recheck = Some(Recheck {
            message: "🔥".into(),
            anchors: vec!["dom:7000000000000000555".into()],
        });
        if let Some((statuses, sends)) = outcome("recheck_taken", setup, &[(ALICE, recheck)]).await
        {
            assert_eq!(sends, [0, 0]);
            assert_eq!(statuses, ["unconfirmed"]);
        }
    }

    #[tokio::test]
    async fn a_late_namesake_gets_nothing_although_the_clicked_row_is_marked() {
        let setup = format!(
            "{SELECT_ON_CLICK} addChat('ALICE', 'Alex', {{ openDelay: 12700 }}); \
             addChat('BOB', 'Alex', {{ openDelay: 3000 }})"
        );
        let targets = [(ALICE, None), (BOB, None)];
        if let Some((_, sends)) = outcome("late_twin_dm", &setup, &targets).await {
            assert_eq!(sends, [0, 1]);
        }
    }

    #[tokio::test]
    async fn a_name_with_a_bar_is_recognised_in_the_open_chat() {
        let setup = "addChat('ALICE', 'Al|ice'); addChat('BOB', 'Bob'); show('ALICE'); \
             history.replaceState(null, '', '?u=201')";
        if let Some((_, sends)) = outcome("bar", setup, &[(ALICE, None)]).await {
            assert_eq!(sends, [1, 0]);
        }
    }

    #[tokio::test]
    async fn a_chat_drawn_anew_right_before_the_click_is_tried_again() {
        let setup = format!(
            "{SELECT_ON_CLICK} addChat('ALICE', 'Alice'); addChat('BOB', 'Bob'); \
             const t = setInterval(() => {{ if (!window.__tsBatch?.acked) return; clearInterval(t); show(open); }}, 0)"
        );
        if let Some((statuses, sends)) = outcome("redrawn", &setup, &[(ALICE, None)]).await {
            assert_eq!((sends, statuses), ([1, 0], vec!["ok".into()]));
        }
    }

    #[tokio::test]
    async fn a_row_name_that_loads_late_does_not_hide_that_it_is_another_chat() {
        // Alice's chat opens by itself, and her row gets its name a moment later
        let setup = "addChat('ALICE', ''); chats['ALICE'].nick = 'Alice'; \
             addChat('BOB', 'Bob', { openDelay: 1500 }); history.replaceState(null, '', '?u=202'); \
             setTimeout(() => show('ALICE'), 50); \
             setTimeout(() => document.querySelector('[data-e2e=\"dm-new-conversation-nickname\"]').textContent = 'Alice', 250)";
        if let Some((_, sends)) = outcome("late_name", setup, &[(BOB, None)]).await {
            assert_eq!(sends, [0, 1]);
        }
    }

    #[tokio::test]
    async fn a_namesake_that_opens_by_itself_gets_nothing() {
        // Also if nobody knows that there is one, because the row has no name or is missing
        for (name, row) in [
            ("namesake_named", "true"),
            ("namesake_empty", "r.querySelector('span').textContent = ''"),
            ("namesake_gone", "r.remove()"),
        ] {
            let setup = format!(
                "addChat('ALICE', 'Alex'); addChat('BOB', 'Alex', {{ openDelay: 1500 }}); \
                 const r = document.querySelector('[data-conversation-id]'); {row}; \
                 setTimeout(() => show('ALICE'), 100)"
            );
            if let Some((statuses, sends)) = outcome(name, &setup, &[(BOB, None)]).await {
                assert_eq!((sends, statuses), ([0, 1], vec!["ok".into()]), "{name}");
            }
        }
    }

    #[tokio::test]
    async fn an_open_chat_that_is_drawn_anew_is_not_taken_for_the_clicked_one() {
        // Alice's row has left the list, and her messages are drawn again while Bob's chat loads
        let setup = "addChat('ALICE', 'Alice'); addChat('BOB', 'Bob', { openDelay: 1500 }); show('ALICE'); \
             const t = setInterval(() => { if (!window.__tsBatch) return; clearInterval(t); \
                 setTimeout(() => document.querySelector('[data-conversation-id=\"ALICE\"]').remove(), 20); \
                 setTimeout(() => { document.querySelector('[data-e2e=\"dm-new-message-list\"]').innerHTML = ''; renderList(); }, 150); \
             }, 1)";
        if let Some((_, sends)) = outcome("drawn_anew", setup, &[(BOB, None)]).await {
            assert_eq!(sends, [0, 1]);
        }
    }

    #[tokio::test]
    async fn a_friend_who_is_not_shown_under_the_known_handle_gets_nothing() {
        for handle in [|_: &str| Some("old_name".into()), |_: &str| None] {
            let setup = format!("addChat('{ALICE}', 'Alice'); addChat('{BOB}', 'Bob')");
            let Some(mut mock) = Mock::open("new_handle", &setup).await else {
                return;
            };
            mock.handle_of = handle;
            let (res, sending) = mock.send(&[(BOB, None)], 90).await;
            assert_eq!(statuses(&res), ["not_opened"]);
            assert!(sending.is_empty());
            assert_eq!([mock.sends(ALICE).await, mock.sends(BOB).await], [0, 0]);
            mock.close().await;
        }
    }

    #[tokio::test]
    async fn a_send_with_a_red_icon_or_without_internet_is_unconfirmed_and_not_repeated() {
        let red = "addChat('ALICE', 'Alice'); addChat('BOB', 'Bob'); new MutationObserver(() => { \
                 const last = [...document.querySelectorAll('.mine')].at(-1); \
                 if (last && !last.querySelector('svg')) last.insertAdjacentHTML('beforeend', \
                     '<div><svg width=20 height=20><path fill=\"rgb(254,44,85)\" d=\"M0 0h20v20z\"/></svg></div>'); \
             }).observe(document.getElementById('pane'), { childList: true, subtree: true })";
        let offline = "addChat('ALICE', 'Alice'); addChat('BOB', 'Bob'); \
             Object.defineProperty(navigator, 'onLine', { get: () => false })";
        for setup in [red, offline] {
            if let Some((statuses, sends)) = outcome("doubt", setup, &[(ALICE, None)]).await {
                assert_eq!(
                    (sends[0], statuses),
                    (1, vec!["unconfirmed".into()]),
                    "{setup}"
                );
            }
        }
    }

    #[tokio::test]
    async fn an_earlier_message_that_came_back_as_a_picture_is_not_sent_again() {
        for (img, expected) in [
            ("<img alt=🔥 width=20 height=20>", "ok"),
            ("<img width=20 height=20>", "unconfirmed"),
        ] {
            let setup = format!(
                "addChat('ALICE', 'Alice'); chats['ALICE'].messages[2].id = '7000000000000000555'; \
                 addMessage('ALICE', 'IMG'); addChat('BOB', 'Bob'); new MutationObserver(() => {{ \
                     for (const s of document.querySelectorAll('.mine span')) if (s.textContent === 'IMG') s.innerHTML = '{img}'; \
                 }}).observe(document.getElementById('pane'), {{ childList: true, subtree: true }})"
            );
            let recheck = Some(Recheck {
                message: "🔥".into(),
                anchors: vec!["dom:7000000000000000555".into()],
            });
            if let Some((statuses, sends)) = outcome("picture", &setup, &[(ALICE, recheck)]).await {
                assert_eq!((sends[0], statuses), (0, vec![expected.into()]), "{img}");
            }
        }
    }

    #[tokio::test]
    async fn the_inbox_is_searched_to_its_end_only_once() {
        // Three friends are not in the inbox, and one who is there is far down
        let setup = format!(
            "for (let i = 0; i < 300; i++) addChat('0:1:100:9' + i, 'Friend ' + i); addChat('{ALICE}', 'Alice')"
        );
        let Some(mut mock) = Mock::open("missing", &setup).await else {
            return;
        };
        let targets = ["0:1:100:1", "0:1:100:2", "0:1:100:3", ALICE].map(|cid| (cid, None));
        let (res, _) = mock.send(&targets, 90).await;
        let not_there = "not_in_sidebar";
        assert_eq!(statuses(&res), [not_there, not_there, not_there, "ok"]);
        let took: Vec<_> = res.unwrap().results.iter().map(|r| r.dispatch_ms).collect();
        assert!(took[0] > 500 && took[1] < 100 && took[2] < 100, "{took:?}");
        mock.close().await;
    }

    #[tokio::test]
    async fn an_open_group_never_gets_the_message_of_a_friend() {
        // The address asks for Bob and his row is marked, but TikTok still shows the top group
        let marked = "addChat('GYM', 'Gym', { title: 'Gym (5)' }); addChat('BOB', 'Bob', { openDelay: 2000 }); \
             show('GYM'); history.replaceState(null, '', '?u=202'); \
             document.querySelector('[data-conversation-id=\"BOB\"]').setAttribute('aria-selected', 'true')";
        // The group takes over the pane while the message is typed
        let typing = "addChat('GYM', 'Bob'); addChat('BOB', 'Bob'); \
             document.addEventListener('input', () => setTimeout(() => { \
                 if (open === 'BOB' && !window.flipped) { window.flipped = true; show('GYM'); } }, 0), true)";
        // The same before the text is in the box
        let composer = "addChat('GYM', 'Gym', { title: 'Gym (5)' }); addChat('BOB', 'Bob'); \
             const type = document.execCommand.bind(document); document.execCommand = (...args) => { \
                 if (window.flipped) return type(...args); \
                 window.flipped = true; chats['BOB'].openDelay = 1500; show('GYM'); }";
        for (name, setup) in [
            ("marked", marked),
            ("typing", typing),
            ("composer", composer),
        ] {
            if let Some((statuses, sends)) = outcome(name, setup, &[(BOB, None)]).await {
                assert_eq!((sends, statuses), ([0, 1], vec!["ok".into()]), "{name}");
            }
        }
    }

    #[tokio::test]
    async fn a_group_that_is_open_already_under_another_title_still_gets_the_message() {
        let setup = format!(
            "addChat('{GYM}', 'Gym', {{ title: 'Gym (5)' }}); addChat('{BOB}', 'Bob'); show('{GYM}')"
        );
        let Some(mut mock) = Mock::open("top_group", &setup).await else {
            return;
        };
        let (res, _) = mock.send(&[(GYM, None)], 90).await;
        assert_eq!(statuses(&res), ["ok"]);
        assert_eq!(mock.sends(GYM).await, 1);
        assert_eq!(mock.sends(BOB).await, 0);
        mock.close().await;
    }

    #[tokio::test]
    async fn a_group_that_is_open_before_the_other_rows_have_names_gets_the_message() {
        // The names of friends load after those of groups, and that of a closed account never does
        for (name, ms) in [("names_late", 300), ("names_never", 600_000)] {
            let setup = format!(
                "addChat('GYM', 'Gym'); addChat('BOB', ''); show('GYM'); setTimeout(() => \
                 document.querySelector('[data-conversation-id=\"BOB\"] span').textContent = 'Bob', {ms})"
            );
            if let Some((statuses, sends)) = outcome(name, &setup, &[(GYM, None)]).await {
                assert_eq!((sends, statuses), ([1, 0], vec!["ok".into()]), "{name}");
            }
        }
    }

    fn base64(bytes: &[u8]) -> String {
        let abc = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for part in bytes.chunks(3) {
            let n = (0..3).fold(0, |n, i| n << 8 | usize::from(*part.get(i).unwrap_or(&0)));
            for i in 0..4 {
                let char = abc[n >> (18 - 6 * i) & 63] as char;
                out.push(if i <= part.len() { char } else { '=' });
            }
        }
        out
    }

    /// Answers every request of the browser itself, so that addresses on tiktok.com show the mock
    /// inbox with `setup`, or the profile of somebody whose ID is the handle without the letters.
    async fn answer_for_tiktok(mock: &Mock, setup: &str) -> tokio::task::JoinHandle<()> {
        use futures_util::{SinkExt, StreamExt};
        use serde_json::{Value, json};
        use tokio_tungstenite::tungstenite::Message;
        let port = std::fs::read_to_string(mock._dir.0.join("profile/DevToolsActivePort")).unwrap();
        let list = format!(
            "http://127.0.0.1:{}/json/list",
            port.lines().next().unwrap()
        );
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let pages = http.get(list).send().await.unwrap().text().await.unwrap();
        let pages: Value = serde_json::from_str(&pages).unwrap();
        let page = pages
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["type"] == "page");
        let ws_url = page.unwrap()["webSocketDebuggerUrl"].as_str().unwrap();
        let (mut ws, _) = tokio_tungstenite::connect_async(ws_url).await.unwrap();
        let call = |id: u64, method: &str, params: Value| {
            let call = json!({ "id": id, "method": method, "params": params });
            Message::Text(call.to_string().into())
        };
        let all = json!({ "patterns": [{ "urlPattern": "*" }] });
        ws.send(call(1, "Fetch.enable", all)).await.unwrap();
        ws.next().await.unwrap().unwrap();
        let inbox = format!(
            "{}<script>{setup}</script>",
            include_str!("../tests/mock_inbox.html")
        );
        tokio::spawn(async move {
            let mut id = 1;
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let event: Value = serde_json::from_str(&text).unwrap();
                if event["method"] != "Fetch.requestPaused" {
                    continue;
                }
                let url = event["params"]["request"]["url"].as_str().unwrap();
                let path = url.strip_prefix("https://www.tiktok.com/").unwrap_or("");
                let (code, body) = if path.starts_with("messages?") {
                    (200, inbox.clone())
                } else if let Some(handle) = path.strip_prefix('@') {
                    let handle = handle.split('?').next().unwrap();
                    let uid: String = handle.chars().filter(char::is_ascii_digit).collect();
                    let user = json!({ "__DEFAULT_SCOPE__": { "webapp.user-detail": { "userInfo":
                        { "user": { "id": uid, "uniqueId": handle } } } } });
                    let start =
                        "<script id=__UNIVERSAL_DATA_FOR_REHYDRATION__ type=application/json>";
                    (200, format!("{start}{user}</script>"))
                } else {
                    (404, String::new())
                };
                id += 1;
                let answer = json!({
                    "requestId": event["params"]["requestId"],
                    "responseCode": code,
                    "responseHeaders": [{ "name": "Content-Type", "value": "text/html; charset=utf-8" }],
                    "body": base64(body.as_bytes()),
                });
                if ws
                    .send(call(id, "Fetch.fulfillRequest", answer))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        })
    }

    #[tokio::test]
    async fn by_address_only_the_chat_of_the_friend_gets_the_message() {
        // `LINK` is when the link to your own profile comes up. Your own chat is there too.
        const INBOX: &str = "addChat('0:1:100:100', 'Me', { uid: 'me100' }); \
             addChat('0:1:100:201', 'Alice', { uid: 'alice201' }); \
             Object.defineProperty(navigator, 'onLine', { get: () => true }); \
             const u = new URLSearchParams(location.search).get('u'); \
             setTimeout(() => show('0:1:100:' + u), 300); \
             setTimeout(() => document.body.insertAdjacentHTML('beforeend', \
                 '<a data-e2e=nav-profile href=\"/@me100\"></a>'), LINK)";
        let (alice, me) = ("0:1:100:201", "0:1:100:100");
        let cases = [
            ("addr_uid", Some("201"), None, None, 0, Some(alice)),
            (
                "addr_changed",
                Some("201"),
                None,
                Some("old"),
                0,
                Some(alice),
            ),
            ("addr_cid", None, Some(alice), None, 0, Some(alice)),
            // Both IDs are in the conversation ID, and nothing tells yet which one is yours
            ("addr_cid_late", None, Some(alice), None, 4000, Some(alice)),
            ("addr_cid_never", None, Some(alice), None, 600_000, None),
            ("addr_me", None, Some(me), None, 600_000, Some(me)),
        ];
        let runs = cases.map(|(name, uid, cid, known, link, expected)| async move {
            let Some(mut mock) = Mock::open(name, "true").await else {
                return;
            };
            let inbox = INBOX.replace("LINK", &link.to_string());
            let server = answer_for_tiktok(&mock, &inbox).await;
            let target = Target {
                label: "Friend".into(),
                user_id: uid.map(Into::into),
                conversation_id: cid.map(Into::into),
                handle: None,
                is_group: false,
                enabled: true,
                message: None,
                days: vec![],
                priority: 0,
            };
            let mut handle = known.map(str::to_string);
            let (sent, seen) = send_dm_via_uid_fallback(
                &mut mock.browser,
                &target,
                &mut handle,
                "🔥",
                None,
                300,
                true,
                2,
                false,
                Instant::now() + Duration::from_secs(170),
                &mut |_| Ok(()),
            )
            .await
            .unwrap();
            let js = "Object.keys(chats).filter((c) => chats[c].sends).join()";
            let got = mock.browser.eval_json(js).await.unwrap();
            let got = got.as_str().filter(|c| !c.is_empty());
            assert_eq!(got, expected, "{name} {handle:?} {sent:?}");
            assert_eq!(seen.is_some_and(|v| v.verified), got.is_some(), "{name}");
            server.abort();
            mock.close().await;
        });
        futures_util::future::join_all(runs).await;
    }

    #[tokio::test]
    async fn another_group_that_stays_open_does_not_get_the_message_of_the_top_group() {
        let setup = format!(
            "addChat('{GYM}', 'Gym', {{ title: 'Gym (5)', openDelay: 7000 }}); \
             addChat('{RUN}', 'Run', {{ title: 'Run (3)' }}); show('{RUN}')"
        );
        let Some(mut mock) = Mock::open("top_group_slow", &setup).await else {
            return;
        };
        let _ = mock.send(&[(GYM, None)], 90).await;
        assert_eq!([mock.sends(GYM).await, mock.sends(RUN).await], [1, 0]);
        mock.close().await;
    }

    #[tokio::test]
    async fn a_chat_drawn_anew_is_tried_again_without_a_marked_row() {
        let setup = "addChat('ALICE', 'Alice'); addChat('BOB', 'Bob'); \
             const t = setInterval(() => { if (!window.__tsBatch?.acked) return; clearInterval(t); show(open); }, 0)";
        if let Some((statuses, sends)) = outcome("redrawn2", setup, &[(ALICE, None)]).await {
            assert_eq!((sends, statuses), ([1, 0], vec!["ok".into()]));
        }
    }

    /// Makes time in the page pass faster
    const FAST: &str = "{ const [st, si, now] = [setTimeout, setInterval, performance.now.bind(performance)]; \
         window.setTimeout = (f, t = 0) => st(f, t / 8); window.setInterval = (f, t) => si(f, t / 8); \
         performance.now = () => now() * 8; }";

    /// A made-up inbox: names that several chats share or that load late, slow chats, one that opens
    /// by itself, rows that go missing, messages that are drawn again and groups with other titles.
    struct RandomInbox {
        setup: String,
        /// Every chat with the time it takes to open, and whether its row stays
        chats: Vec<(String, u64, bool)>,
        specs: Vec<BatchTargetSpec>,
    }

    impl RandomInbox {
        fn new(seed: u64) -> Self {
            let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
            let mut below = |n: usize| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 20) as usize % n
            };
            let names = [
                "Alex", "Bob", "🔥", "Ana ", "ana", "Zoë", "Alex ", "李", "Gym",
            ];
            let mut setup = FAST.to_string();
            let mut chats = Vec::new();
            let count = 2 + below(5);
            for k in 0..count {
                let is_group = below(4) == 0;
                let cid = match is_group {
                    true => format!("70000000000000002{k:02}"),
                    false => format!("0:1:100:{}", 201 + k),
                };
                let name = names[below(names.len())];
                let open = [20, 20, 100, 400, 900, 1500, 3000, 7000, 13000][below(9)];
                let history = [0, 0, 300, 1200][below(4)];
                let title = match (is_group, below(3)) {
                    (true, 0) => format!("{name} ({})", 3 + k),
                    (true, 1) => "Another title".into(),
                    _ => name.to_string(),
                };
                let late = (below(5) < 2).then(|| 50 + below(850));
                let shown = if late.is_some() { "" } else { name };
                setup += &format!(
                    "addChat('{cid}', '{shown}', {{ openDelay: {open}, historyDelay: {history}, title: '{title}' }});"
                );
                let row = format!("document.querySelector('[data-conversation-id=\"{cid}\"]')");
                if let Some(ms) = late {
                    setup += &format!(
                        "setTimeout(() => {{ const r = {row}; if (r) r.querySelector('span').textContent = '{name}'; }}, {ms});"
                    );
                }
                let stays = below(6) > 0;
                if !stays {
                    setup += &format!("setTimeout(() => {row}?.remove(), {});", below(1500));
                }
                chats.push((cid, open, stays));
            }
            if below(5) < 3 {
                let (cid, ..) = &chats[below(count)];
                let ms = [0, 30, 100, 300, 800, 2000][below(6)];
                setup += &format!("setTimeout(() => show('{cid}'), {ms});");
            }
            if below(3) == 0 {
                setup += SELECT_ON_CLICK;
            }
            if below(3) == 0 {
                let ms = [700, 1900][below(2)];
                setup += &format!(
                    "setInterval(() => {{ const l = document.querySelector('[data-e2e=\"dm-new-message-list\"]'); \
                     if (l) {{ l.innerHTML = ''; renderList(); }} }}, {ms});"
                );
            }
            let first = below(count);
            let specs = (0..1 + below(count.min(4)))
                .map(|n| {
                    let (cid, ..) = &chats[(first + n) % count];
                    BatchTargetSpec {
                        idx: n,
                        cid: cid.clone(),
                        message: format!("for {cid}"),
                        handle: real_handle(cid).filter(|_| below(8) > 0),
                        titles: vec![],
                        recheck: None,
                    }
                })
                .collect();
            Self {
                setup,
                chats,
                specs,
            }
        }
    }

    /// `TIKTOK_STREAK_SEEDS=100-900` tries other inboxes than the usual ones.
    #[tokio::test]
    async fn in_random_inboxes_nobody_gets_the_message_of_somebody_else() {
        let seeds = std::env::var("TIKTOK_STREAK_SEEDS").unwrap_or("1-15".into());
        let (from, to) = seeds.split_once('-').expect("from-to");
        let (from, to): (u64, u64) = (from.parse().unwrap(), to.parse().unwrap());
        let Some(mut mock) = Mock::open(&format!("random_{from}"), "true").await else {
            return;
        };
        let (mut sent, mut too_slow, mut missed) = (0, 0, Vec::new());
        for seed in from..=to {
            let inbox = RandomInbox::new(seed);
            Mock::load(&mut mock.browser, &mock.url, &inbox.setup).await;
            let res = run_sidebar_batch(
                &mut mock.browser,
                &inbox.specs,
                0,
                300,
                true,
                2,
                Duration::from_secs(90),
                &mut |_, _| Ok(()),
            )
            .await
            .unwrap();
            let js = "Object.fromEntries(Object.entries(chats).map(([cid, c]) => \
                 [cid, c.messages.map((m) => m.text).filter((t) => t.startsWith('for '))]))";
            let got = mock.browser.eval_json(js).await.unwrap();
            let what = || format!("seed {seed}: {got}\n{:?}\n{}", res.results, inbox.setup);
            for (cid, open, stays) in &inbox.chats {
                let messages: Vec<String> = serde_json::from_value(got[cid].clone()).unwrap();
                let spec = inbox.specs.iter().find(|s| s.cid == *cid);
                assert!(messages.len() <= 1, "twice, {}", what());
                assert!(
                    messages.iter().all(|m| *m == format!("for {cid}")),
                    "wrong chat, {}",
                    what()
                );
                let Some(spec) = spec else { continue };
                let status = res.results[spec.idx].status.as_str();
                match status {
                    "ok" => assert_eq!(messages.len(), 1, "never sent, {}", what()),
                    "unconfirmed" => {}
                    _ => assert!(messages.is_empty(), "sent after all, {}", what()),
                }
                if messages.len() == 1 {
                    sent += 1;
                } else if *open > 3000 || !stays || (spec.handle.is_none() && cid.contains(':')) {
                    too_slow += 1;
                } else {
                    missed.push(format!("{seed} {cid} {}", res.results[spec.idx].error));
                }
            }
        }
        println!(
            "sent {sent}, too slow or unknown {too_slow}, missed {}: {missed:#?}",
            missed.len()
        );
        mock.close().await;
    }
}
