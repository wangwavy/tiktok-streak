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

#[derive(Debug, Serialize)]
pub struct BatchTargetSpec {
    pub idx: usize,
    pub cid: String,
    pub message: String,
}

#[derive(Debug, Deserialize)]
pub struct BatchItemResult {
    pub idx: usize,
    pub status: String, // "ok" | "not_in_sidebar" | "auth_required" | "failed"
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
        attributeFilter: ['disabled', 'aria-disabled', 'class', 'style', 'hidden']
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

// Extracts a stable per-message identity key from React fiber or DOM attributes
const getItemKey = (el) => {
    if (!el) return '';
    const domId = el.getAttribute('data-message-id') || el.getAttribute('data-msg-id') || el.id;
    if (domId) return `dom:${domId}`;
    const fk = Object.keys(el).find(k => k.startsWith('__reactFiber$') || k.startsWith('__reactInternalInstance$'));
    if (fk) {
        let cur = el[fk];
        for (let d = 0; d < 6 && cur; d++) {
            if (cur.key !== null && cur.key !== undefined && String(cur.key).length > 0) {
                return `rk:${cur.key}`;
            }
            cur = cur.return;
        }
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
    const last = items.length > 0 ? items[items.length - 1] : null;
    const lastKeys = items
        .slice(-3)
        .map(getItemKey)
        .filter(k => isKeyUniqueIn(items, k));
    const lastKey = lastKeys.length > 0 ? lastKeys[lastKeys.length - 1] : '';
    return {
        count: items.length,
        lastKey,
        lastKeys,
        sig: last ? norm(last.textContent).slice(0, 80) : ''
    };
};

const getNewItemsSince = (list, baseline) => {
    const items = [...list.querySelectorAll('[data-e2e="dm-new-chat-item"]')];
    if (items.length === 0) return [];
    const anchorKeys = baseline.lastKeys && baseline.lastKeys.length > 0
        ? baseline.lastKeys
        : (baseline.lastKey ? [baseline.lastKey] : []);
    for (let k = anchorKeys.length - 1; k >= 0; k--) {
        const anchor = anchorKeys[k];
        for (let i = items.length - 1; i >= 0; i--) {
            if (getItemKey(items[i]) === anchor) {
                return items.slice(i + 1);
            }
        }
    }
    if (items.length > baseline.count) {
        return items.slice(baseline.count);
    }
    const lastSig = norm(items[items.length - 1].textContent).slice(0, 80);
    if (baseline.sig && lastSig !== baseline.sig) {
        return items.slice(-3);
    }
    return [];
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
            if (snippet && readItemText(newer[i], multiline).includes(snippet)) {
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
    if (hasFailIcon(matched)) {
        return { ok: false, terminal: true, error: 'TikTok rejected the message (red failure icon shown)' };
    }
    // Check immediate single-message wrapper only (never a multi-message group container)
    const parent = matched.parentElement;
    if (parent && parent !== list && parent.querySelectorAll('[data-e2e="dm-new-chat-item"]').length === 1 && hasFailIcon(parent)) {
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

const pasteAndSubmit = async (message) => {
    if (checkPrivacyBlock()) {
        return { ok: false, terminal: true, error: 'Message blocked by TikTok privacy settings' };
    }
    const input = findEditor();
    if (!input) {
        return { ok: false, terminal: false, error: 'Message input not found' };
    }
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
        return { ok: false, terminal: false, error: 'Message stayed in input box (did not submit)', baseline };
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
                if (snippet && readItemText(newer[i], multiline).includes(snippet)) {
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
    run_timeout_secs: u64,
) -> Result<BatchRunResponse> {
    let specs_json = serde_json::to_string(specs)?;
    let preload_cid_json = serde_json::to_string(&preload_cid.unwrap_or(""))?;
    let preload_uid_json = serde_json::to_string(&preload_uid.unwrap_or(""))?;
    let verify_flag = if verify_delivery { "true" } else { "false" };

    // Size CDP timeout dynamically from config bounds and keep a 10s safety margin below run_timeout_secs.
    let estimated_secs = 25
        + (settle_ms / 1000)
        + (specs.len() as u64) * (4 + (pacing_ms / 1000) + (max_retries as u64) * 3);
    let max_allowed = run_timeout_secs.saturating_sub(10).max(20);
    let cdp_timeout_secs = estimated_secs.min(max_allowed);
    let verify_reserve_secs = if verify_delivery {
        ((specs.len() as u64) * 2 + (settle_ms / 1000) + 4).clamp(12, 25)
    } else {
        (settle_ms / 1000) + 5
    };
    let verify_deadline_ms = cdp_timeout_secs.saturating_sub(3).max(15) * 1000;
    let dispatch_deadline_ms = cdp_timeout_secs.saturating_sub(verify_reserve_secs).max(12) * 1000;

    let js = format!(
        r#"(async () => {{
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
            let currentActiveCid = null;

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

                const prevHeader = readHeader();
                const prevNick = prevHeader.split('|')[0] || '';
                const prevItems = [...(findMsgList()?.querySelectorAll('[data-e2e="dm-new-chat-item"]') || [])];
                const prevLastNode = prevItems.length > 0 ? prevItems[prevItems.length - 1] : null;
                const nickEl = wrap.querySelector('[data-e2e="dm-new-conversation-nickname"], [class*="InfoNickname"], [class*="Nickname"]');
                const rowNick = (nickEl?.textContent || '').trim() || ((wrap.innerText || '').split('\n')[0] || '').trim();
                const selectedOther = (() => {{
                    const sel = document.querySelector('[data-conversation-id][aria-selected="true"], [data-conversation-id]:has([aria-selected="true"])');
                    const sc = sel ? sel.getAttribute('data-conversation-id') : '';
                    return sc && sc !== cid;
                }})();
                const autoOpenedMatch =
                    currentActiveCid === null &&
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
                    currentActiveCid === null &&
                    preloadCid &&
                    cid === preloadCid &&
                    preloadUid &&
                    urlUid === preloadUid &&
                    cid.split(':').includes(preloadUid) &&
                    !selectedOther &&
                    !headerConflicts;
                const alreadyActive =
                    (currentActiveCid !== null && currentActiveCid === cid) ||
                    clickable.getAttribute('aria-selected') === 'true' ||
                    wrap.getAttribute('aria-selected') === 'true' ||
                    !!wrap.querySelector('[aria-selected="true"]') ||
                    autoOpenedMatch ||
                    preloadedMatch;

                const rect = clickable.getBoundingClientRect();
                if (rect.top < 0 || rect.bottom > window.innerHeight) {{
                    clickable.scrollIntoView({{ block: 'center' }});
                }}
                clickable.click();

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

                if (!switched) return {{ found: true, header: '', blocked: '', switchFailed: true }};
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
                return {{ found: true, header: switched.header, blocked: switched.blocked, switchFailed: false }};
            }};

            const isAuthBlocked = () =>
                (window.location.href || '').toLowerCase().includes('tiktok.com/login') || hasVisibleCaptcha();

            const outMap = new Map();
            const dispatched = [];
            const tDispatchStart = performance.now();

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
                            idx: d.spec.idx, status: 'failed', header: d.header,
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
                        verify_total_ms: 0
                    }};
                }}

                let attemptOk = false;
                let lastErr = 'Unknown error';
                let lastHeader = '';
                let notInSidebar = false;
                let savedBaseline = null;
                let savedSentKey = '';

                for (let attempt = 1; attempt <= maxRetries; attempt++) {{
                    if (attempt > 1) await sleep(400);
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

                    // Retry duplicate guard: only skip resend if a strictly newer message matching snippet appeared
                    if (savedBaseline) {{
                        const list = findMsgList();
                        if (list) {{
                            const newer = getNewItemsSince(list, savedBaseline);
                            const expNorm = norm(spec.message);
                            const multi = expNorm.includes('\n');
                            const snip = Array.from(expNorm).slice(0, 12).join('');
                            const baseKeySet = new Set(savedBaseline.lastKeys || []);
                            for (let j = newer.length - 1; j >= 0; j--) {{
                                if (snip && readItemText(newer[j], multi).includes(snip)) {{
                                    const k = getItemKey(newer[j]);
                                    if (k && !baseKeySet.has(k)) {{
                                        const allItems = [...list.querySelectorAll('[data-e2e="dm-new-chat-item"]')];
                                        if (isKeyUniqueIn(allItems, k)) savedSentKey = k;
                                    }}
                                    attemptOk = true;
                                    break;
                                }}
                            }}
                            if (attemptOk) break;
                        }}
                    }}

                    const sendRes = await pasteAndSubmit(spec.message);
                    if (sendRes.baseline && !savedBaseline) savedBaseline = sendRes.baseline;
                    if (sendRes.ok) {{
                        savedSentKey = sendRes.sentKey || '';
                        attemptOk = true;
                        break;
                    }}
                    lastErr = sendRes.error || 'Dispatch failed';
                    if (sendRes.terminal) break;
                }}

                const dispatchMs = Math.round(performance.now() - tItem);
                if (notInSidebar) {{
                    outMap.set(spec.idx, {{
                        idx: spec.idx, status: 'not_in_sidebar', header: '', error: '',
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
                        idx: spec.idx, status: 'failed', header: lastHeader, error: lastErr,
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
                                    idx: remItem.spec.idx, status: 'failed', header: remItem.header,
                                    error: 'Stopped verification before batch timeout to preserve verified results',
                                    dispatch_ms: remItem.dispatchMs, verify_ms: 0
                                }});
                            }}
                            break;
                        }}

                        if (isAuthBlocked()) {{
                            const errMsg = hasVisibleCaptcha()
                                ? 'TikTok CAPTCHA/verification shown during verification'
                                : 'TikTok login required during verification';
                            outMap.set(d.spec.idx, {{
                                idx: d.spec.idx, status: 'auth_required', header: d.header, error: errMsg,
                                dispatch_ms: d.dispatchMs, verify_ms: Math.round(performance.now() - tV)
                            }});
                            for (let r = k + 1; r < dispatched.length; r++) {{
                                const remItem = dispatched[r];
                                outMap.set(remItem.spec.idx, {{
                                    idx: remItem.spec.idx, status: 'failed', header: remItem.header,
                                    error: 'Skipped verification due to auth/CAPTCHA abort',
                                    dispatch_ms: remItem.dispatchMs, verify_ms: 0
                                }});
                            }}
                            break;
                        }}

                        if (currentActiveCid !== d.spec.cid) {{
                            const openBudget = Math.max(400, verifyDeadline - performance.now() - 800);
                            const opened = await openByCid(d.spec.cid, openBudget);
                            if (!opened.found || opened.switchFailed) {{
                                outMap.set(d.spec.idx, {{
                                    idx: d.spec.idx, status: 'failed', header: d.header,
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
                                    idx: remItem.spec.idx, status: 'failed', header: remItem.header,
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
                        const v = await waitAndVerifyCurrentChat(d.spec.message, d.baseline, d.sentKey, verifyWait);
                        outMap.set(d.spec.idx, {{
                            idx: d.spec.idx,
                            status: v.ok ? 'ok' : 'failed',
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
                verify_total_ms: verifyTotalMs
            }};
        }})()"#
    );

    let val = browser
        .eval_json_with_timeout(&js, Duration::from_secs(cdp_timeout_secs))
        .await?;
    Ok(serde_json::from_value(val)?)
}

/// Fallback path for DM targets not currently present in the inbox sidebar (navigates via immutable `u=<uid>`).
#[allow(clippy::too_many_arguments)]
pub async fn send_dm_via_uid_fallback(
    browser: &mut BrowserSession,
    target: &Target,
    message: &str,
    settle_ms: u64,
    verify_delivery: bool,
    max_retries: u8,
    verbose: bool,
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
                const bottomTxt = (document.querySelector('[data-e2e="dm-new-chat-bottom"], [data-e2e="message-input-area"]')?.textContent || '').toLowerCase();
                const privacyBlocked = [
                    'you can only send messages to friends',
                    "due to this user's privacy settings",
                    'cannot send messages to this user',
                    "you can't send messages",
                    'cannot send more messages'
                ].some(p => bottomTxt.includes(p));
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

        let msg_json = serde_json::to_string(message)?;
        let verify_flag = if verify_delivery { "true" } else { "false" };
        let send_and_verify = format!(
            r#"(async () => {{
                {SHARED_DOM_HELPERS}
                if ((window.location.href || '').toLowerCase().includes('tiktok.com/login') || hasVisibleCaptcha()) {{
                    return {{ submitted: false, auth_required: true, terminal: true, error: 'TikTok auth or CAPTCHA required', verified: false }};
                }}
                const res = await pasteAndSubmit({msg_json});
                if (!res.ok) return {{ submitted: false, auth_required: false, terminal: !!res.terminal, error: res.error || 'Dispatch failed', verified: false }};
                await sleep({settle_ms});
                if (!{verify_flag}) return {{ submitted: true, auth_required: false, terminal: true, error: '', verified: true }};
                if ((window.location.href || '').toLowerCase().includes('tiktok.com/login') || hasVisibleCaptcha()) {{
                    return {{ submitted: true, auth_required: true, terminal: true, error: 'TikTok auth or CAPTCHA required', verified: false }};
                }}
                const v = await waitAndVerifyCurrentChat({msg_json}, res.baseline || {{ count: 0, lastKey: '', lastKeys: [], sig: '' }}, res.sentKey || '', 1200);
                // Once submitted, never retry-send to avoid duplicate messages
                return {{ submitted: true, auth_required: false, terminal: true, error: v.error || '', verified: v.ok }};
            }})()"#
        );

        let eval_timeout = Duration::from_millis(settle_ms.saturating_add(15_000));
        let v = browser
            .eval_json_with_timeout(&send_and_verify, eval_timeout)
            .await?;
        let submitted = v
            .get("submitted")
            .and_then(|x| x.as_bool())
            .unwrap_or(false);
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
}
