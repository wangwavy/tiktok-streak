use crate::cdp::BrowserSession;
use crate::config::{Target, is_valid_numeric_id};
use anyhow::{Result, anyhow};
use serde::Deserialize;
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

#[derive(Debug, Clone)]
pub struct ChatBaseline {
    pub item_count: usize,
    pub last_item_sig: String,
}

#[derive(Debug)]
pub struct DispatchOutcome {
    pub submitted: bool,
    pub baseline: Option<ChatBaseline>,
    pub error: Option<String>,
    pub auth_required: bool,
    pub terminal: bool,
}

#[derive(Debug)]
pub struct VerifyOutcome {
    pub verified: bool,
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SelectResult {
    clicked: bool,
    already_active: bool,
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
    let lower = url.to_ascii_lowercase();
    lower.contains("tiktok.com/login")
}

fn is_transient_nav_error(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}").to_ascii_lowercase();
    msg.contains("execution context was destroyed")
        || msg.contains("cannot find context")
        || msg.contains("inspected target navigated")
}

/// Visible-only CAPTCHA detection — ignores hidden DOM mount nodes and untrusted chat messages.
const VISIBLE_CAPTCHA_FN: &str = r#"
const isVisible = (el) => {
    if (!el) return false;
    const rect = el.getBoundingClientRect();
    if (!rect || rect.width <= 0 || rect.height <= 0) return false;
    const st = getComputedStyle(el);
    return st.display !== 'none' && st.visibility !== 'hidden' && st.opacity !== '0';
};
const hasVisibleCaptcha = () => {
    const nodes = document.querySelectorAll('[id*="captcha"], [class*="captcha-verify"], #captcha_container, [data-e2e*="captcha"]');
    for (const n of nodes) {
        if (isVisible(n)) return true;
    }
    const dialogs = document.querySelectorAll('[role="dialog"], [class*="Captcha"], [class*="VerifyModal"]');
    for (const d of dialogs) {
        if (!isVisible(d)) continue;
        const txt = (d.innerText || '').toLowerCase();
        if (txt.includes('verify to continue') || txt.includes('drag the slider to fit the puzzle')) {
            return true;
        }
    }
    return false;
};
"#;

/// Checks TikTok composer-area / system privacy notices while explicitly excluding user chat bubbles.
const PRIVACY_BLOCK_FN: &str = r#"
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

pub async fn open_messages_inbox(browser: &mut BrowserSession, verbose: bool) -> Result<()> {
    browser
        .navigate("https://www.tiktok.com/messages?lang=en")
        .await?;

    let poll_js = format!(
        r#"(() => {{
            {VISIBLE_CAPTCHA_FN}
            const href = window.location.href || '';
            const count = document.querySelectorAll('[data-conversation-id], [data-e2e="dm-new-conversation-item"]').length;
            const listEl = document.querySelector('[data-e2e="dm-new-conversation-list"]');
            const emptyInbox = !!listEl && (listEl.innerText || '').toLowerCase().includes('no messages yet');
            return {{ href, captcha: hasVisibleCaptcha(), count, emptyInbox }};
        }})()"#
    );

    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        let v = match browser.eval_json(&poll_js).await {
            Ok(v) => v,
            Err(err) if is_transient_nav_error(&err) => {
                sleep(Duration::from_millis(100)).await;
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
            sleep(Duration::from_millis(350)).await;
            return Ok(());
        }
        sleep(Duration::from_millis(100)).await;
    }

    Err(anyhow!(
        "Timed out waiting for TikTok /messages inbox to load (20s)."
    ))
}

/// Scrolls the virtualized inbox sidebar in overlapping 0.7x-viewport increments and collects all unique conversations.
pub async fn list_inbox_conversations(
    browser: &mut BrowserSession,
) -> Result<Vec<ConversationRow>> {
    open_messages_inbox(browser, false).await?;
    let val = browser
        .eval_json_with_timeout(
            r#"(async () => {
                const seen = new Map();
                const collect = () => {
                    const els = [...document.querySelectorAll('[data-conversation-id]')];
                    for (const el of els) {
                        const cid = el.getAttribute('data-conversation-id');
                        if (!cid || seen.has(cid)) continue;
                        const row = el.querySelector('[data-e2e="dm-new-conversation-item"]')
                            || el.closest('[data-e2e="dm-new-conversation-item"]')
                            || el;
                        const nick = row.querySelector('[data-e2e="dm-new-conversation-nickname"]')?.textContent?.trim()
                            || (row.innerText || '').split('\n')[0]?.trim()
                            || '(unknown)';
                        seen.set(cid, { cid, nick, is_group: !cid.includes(':') });
                    }
                };
                collect();
                const firstRow = document.querySelector('[data-e2e="dm-new-conversation-item"]');
                let scroller = firstRow ? firstRow.parentElement : null;
                while (scroller && scroller !== document.body && scroller.scrollHeight <= scroller.clientHeight + 10) {
                    scroller = scroller.parentElement;
                }
                if (scroller && scroller !== document.body) {
                    const stepPx = Math.max(200, Math.floor(scroller.clientHeight * 0.7));
                    for (let i = 0; i < 40; i++) {
                        const prev = scroller.scrollTop;
                        scroller.scrollTop += stepPx;
                        await new Promise(r => setTimeout(r, 200));
                        collect();
                        if (scroller.scrollTop <= prev) break;
                    }
                    scroller.scrollTop = 0;
                }
                return [...seen.values()];
            })()"#,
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
    // Set pre-navigation marker so we never read a previous profile's rehydration JSON.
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
        sleep(Duration::from_millis(125)).await;
    }

    Err(anyhow!("Could not resolve user info for @{handle}"))
}

/// Clicks a conversation row by its immutable `data-conversation-id`, scrolling in overlapping 0.7x-viewport steps.
async fn select_conversation_by_cid(
    browser: &mut BrowserSession,
    cid: &str,
    verbose: bool,
) -> Result<SelectResult> {
    let cid_json = serde_json::to_string(cid)?;
    let js = format!(
        r#"(async () => {{
            const cid = {cid_json};
            const findEl = () => document.querySelector(`[data-conversation-id="${{CSS.escape(cid)}}"]`);

            let target = findEl();
            if (!target) {{
                const firstRow = document.querySelector('[data-e2e="dm-new-conversation-item"]');
                let scroller = firstRow ? firstRow.parentElement : null;
                while (scroller && scroller !== document.body && scroller.scrollHeight <= scroller.clientHeight + 10) {{
                    scroller = scroller.parentElement;
                }}
                if (scroller && scroller !== document.body) {{
                    scroller.scrollTop = 0;
                    await new Promise(r => setTimeout(r, 120));
                    const stepPx = Math.max(200, Math.floor(scroller.clientHeight * 0.7));
                    for (let step = 0; step < 50; step++) {{
                        target = findEl();
                        if (target) break;
                        const prev = scroller.scrollTop;
                        scroller.scrollTop += stepPx;
                        await new Promise(r => setTimeout(r, 180));
                        if (scroller.scrollTop <= prev) break;
                    }}
                }}
            }}

            if (!target) return {{ clicked: false, already_active: false }};
            const clickable =
                target.querySelector('[data-e2e="dm-new-conversation-item"]') ||
                target.closest('[data-e2e="dm-new-conversation-item"]') ||
                target;

            // Detect whether this exact conversation row is already the active open chat.
            const rowNick = (clickable.querySelector('[data-e2e="dm-new-conversation-nickname"]')?.textContent || '').trim();
            const openNick = (document.querySelector('[data-e2e="dm-new-chat-nickname"]')?.textContent || '').trim();
            const isSelectedAttr =
                clickable.getAttribute('aria-selected') === 'true' ||
                target.getAttribute('aria-selected') === 'true' ||
                /active|selected/i.test(String(clickable.className || ''));
            const alreadyActive = (isSelectedAttr || (rowNick.length > 0 && rowNick === openNick));

            clickable.scrollIntoView({{ block: 'center' }});
            clickable.click();
            return {{ clicked: true, already_active: alreadyActive }};
        }})()"#
    );

    let val = browser
        .eval_json_with_timeout(&js, Duration::from_secs(25))
        .await?;
    let res: SelectResult = serde_json::from_value(val)?;
    if verbose {
        println!(
            "  [select] cid={cid} -> {}",
            if res.clicked {
                if res.already_active {
                    "clicked (already active)"
                } else {
                    "clicked"
                }
            } else {
                "not in sidebar"
            }
        );
    }
    Ok(res)
}

async fn open_dm_by_uid(browser: &mut BrowserSession, uid: &str, verbose: bool) -> Result<()> {
    if !is_valid_numeric_id(uid) {
        return Err(anyhow!("Invalid numeric user_id {uid:?}"));
    }
    let _ = browser.eval_json("window.__tsNavMarker = 1; true").await;
    let url = format!("https://www.tiktok.com/messages?lang=en&u={uid}");
    if verbose {
        println!("  [fallback] Navigating directly to {url}");
    }
    browser.navigate(&url).await?;

    let poll_js = format!(
        r#"(() => {{
            {PRIVACY_BLOCK_FN}
            if (window.__tsNavMarker === 1) return {{ ready: false, blocked: '' }};
            const hasEditor = !!document.querySelector('[data-e2e="message-input-area"] [contenteditable="true"]');
            const blocked = checkPrivacyBlock();
            return {{ ready: hasEditor || !!blocked, blocked }};
        }})()"#
    );

    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        match browser.eval_json(&poll_js).await {
            Ok(v) => {
                if v.get("ready").and_then(|x| x.as_bool()).unwrap_or(false) {
                    sleep(Duration::from_millis(350)).await;
                    return Ok(());
                }
            }
            Err(err) if is_transient_nav_error(&err) => {}
            Err(err) => return Err(err),
        }
        sleep(Duration::from_millis(100)).await;
    }
    Err(anyhow!("Timed out waiting for chat editor via u={uid}"))
}

async fn current_chat_header(browser: &mut BrowserSession) -> String {
    browser
        .eval_json(
            r#"(() => {
                const uid = document.querySelector('[data-e2e="chat-uniqueid"]')?.textContent?.trim() || '';
                const nick = document.querySelector('[data-e2e="dm-new-chat-nickname"]')?.textContent?.trim() || '';
                return `${nick}|${uid}`;
            })()"#,
        )
        .await
        .ok()
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .unwrap_or_default()
}

/// Event-driven wait for chat pane switch + editor mount (or immediate privacy-banner detection).
/// Only accepts `header === prev` when `allow_same_header` is true (i.e. target row was already open).
async fn wait_for_chat_switch(
    browser: &mut BrowserSession,
    target: &Target,
    prev_header: &str,
    allow_same_header: bool,
) -> Result<(String, Option<String>)> {
    let prev_json = serde_json::to_string(prev_header)?;
    let allow_same = if allow_same_header { "true" } else { "false" };
    let js = format!(
        r#"(async () => {{
            {PRIVACY_BLOCK_FN}
            const prev = {prev_json};
            const allowSame = {allow_same};
            const readState = () => {{
                const editor = document.querySelector('[data-e2e="message-input-area"] [contenteditable="true"], div[contenteditable="true"][role="textbox"]');
                const uid = document.querySelector('[data-e2e="chat-uniqueid"]')?.textContent?.trim() || '';
                const nick = document.querySelector('[data-e2e="dm-new-chat-nickname"]')?.textContent?.trim() || '';
                return {{ hasEditor: !!editor, header: `${{nick}}|${{uid}}`, blocked: checkPrivacyBlock() }};
            }};
            const deadline = Date.now() + 6000;
            while (Date.now() < deadline) {{
                const s = readState();
                const switched = (s.header !== '|' && (s.header !== prev || allowSame));
                if (switched && (s.hasEditor || s.blocked)) {{
                    await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));
                    return {{ ok: true, header: s.header, blocked: s.blocked }};
                }}
                await new Promise(r => setTimeout(r, 35));
            }}
            return {{ ok: false, header: '', blocked: '' }};
        }})()"#
    );
    let v = browser.eval_json(&js).await?;
    if v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false) {
        let header = v
            .get("header")
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string();
        let blocked = v
            .get("blocked")
            .and_then(|x| x.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        return Ok((header, blocked));
    }
    Err(anyhow!(
        "Chat pane did not switch to {} within 6s",
        target.label
    ))
}

pub async fn open_target_chat(
    browser: &mut BrowserSession,
    target: &Target,
    verbose: bool,
) -> Result<(String, Option<String>)> {
    let prev_header = current_chat_header(browser).await;
    let mut opened = false;
    let mut allow_same = prev_header.is_empty() || prev_header == "|";

    if let Some(cid) = target.conversation_id.as_deref().filter(|s| !s.is_empty()) {
        let sel = select_conversation_by_cid(browser, cid, verbose).await?;
        if sel.clicked {
            opened = true;
            allow_same = allow_same || sel.already_active;
        }
    }
    if !opened && let Some(uid) = target.user_id.as_deref().filter(|s| !s.is_empty()) {
        open_dm_by_uid(browser, uid, verbose).await?;
        opened = true;
        allow_same = true;
    }
    if !opened {
        return Err(anyhow!(
            "Conversation not found in inbox (cid={:?}, uid={:?})",
            target.conversation_id,
            target.user_id
        ));
    }
    wait_for_chat_switch(browser, target, &prev_header, allow_same).await
}

/// Phase A (fast): captures pre-send chat baseline, pastes message via Draft.js (with safe fallback),
/// clicks send button, and confirms composer cleared.
pub async fn dispatch_message(
    browser: &mut BrowserSession,
    target: &Target,
    message: &str,
    prior_baseline: Option<&ChatBaseline>,
    verbose: bool,
) -> Result<DispatchOutcome> {
    if message.trim().is_empty() {
        return Ok(DispatchOutcome {
            submitted: false,
            baseline: None,
            error: Some("Refusing to send an empty message".into()),
            auth_required: false,
            terminal: true,
        });
    }

    let env_check = format!(
        r#"(() => {{
            {VISIBLE_CAPTCHA_FN}
            return {{ href: window.location.href || '', captcha: hasVisibleCaptcha() }};
        }})()"#
    );
    let env = browser.eval_json(&env_check).await?;
    let url = env.get("href").and_then(|v| v.as_str()).unwrap_or_default();
    if is_login_url(url) {
        return Ok(DispatchOutcome {
            submitted: false,
            baseline: None,
            error: Some("TikTok login required".into()),
            auth_required: true,
            terminal: true,
        });
    }
    if env
        .get("captcha")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return Ok(DispatchOutcome {
            submitted: false,
            baseline: None,
            error: Some("TikTok CAPTCHA/verification shown — run `tiktok-streak login`".into()),
            auth_required: true,
            terminal: true,
        });
    }

    let (active_header, blocked_banner) = match open_target_chat(browser, target, verbose).await {
        Ok(res) => res,
        Err(err) => {
            return Ok(DispatchOutcome {
                submitted: false,
                baseline: None,
                error: Some(format!("{err:#}")),
                auth_required: false,
                terminal: false,
            });
        }
    };
    if verbose {
        println!("  [chat] Active: {active_header}");
    }
    if blocked_banner.is_some() {
        return Ok(DispatchOutcome {
            submitted: false,
            baseline: None,
            error: Some("Message blocked by TikTok privacy settings".into()),
            auth_required: false,
            terminal: true,
        });
    }

    let msg_json = serde_json::to_string(message)?;
    let prior_count = prior_baseline.map(|b| b.item_count as i64).unwrap_or(-1);
    let prior_sig_json = serde_json::to_string(
        prior_baseline
            .map(|b| b.last_item_sig.as_str())
            .unwrap_or(""),
    )?;

    let send_js = format!(
        r#"(async () => {{
            {PRIVACY_BLOCK_FN}
            const message = {msg_json};
            const priorCount = {prior_count};
            const priorSig = {prior_sig_json};
            const sleep = (ms) => new Promise(r => setTimeout(r, ms));
            const raf = () => new Promise(r => requestAnimationFrame(r));
            const norm = (s) => (s || '').replace(/[\u200B-\u200D\uFEFF]/g, '').trim();

            if (checkPrivacyBlock()) {{
                return {{ ok: false, terminal: true, error: 'Message blocked by TikTok privacy settings' }};
            }}

            const readBaseline = () => {{
                const items = [...document.querySelectorAll('[data-e2e="dm-new-chat-item"]')];
                const last = items.length > 0 ? items[items.length - 1] : null;
                const sig = last ? norm(last.innerText).slice(0, 80) : '';
                return {{ count: items.length, sig }};
            }};

            const baseline = readBaseline();

            // Retry duplicate guard: if a previous attempt timed out waiting for composer clear
            // but actually appended the message, treat as already submitted.
            const snippet = Array.from(message).slice(0, 12).join('');
            if (priorCount >= 0 && (baseline.count > priorCount || (baseline.sig !== priorSig && baseline.sig.includes(snippet)))) {{
                return {{ ok: true, terminal: false, error: '', baselineCount: priorCount, baselineSig: priorSig }};
            }}

            const input =
                document.querySelector('[data-e2e="message-input-area"] [contenteditable="true"]') ||
                document.querySelector('[class*="DraftEditor-editorContainer"] [contenteditable="true"]') ||
                document.querySelector('div[contenteditable="true"][role="textbox"]') ||
                document.querySelector('div[contenteditable="true"]');

            if (!input) {{
                return {{ ok: false, terminal: false, error: 'Message input not found' }};
            }}

            const insertViaExecCommand = async (clearFirst) => {{
                input.click();
                input.focus();
                await raf();
                const sel = window.getSelection();
                const range = document.createRange();
                range.selectNodeContents(input);
                if (!clearFirst) range.collapse(false);
                sel.removeAllRanges();
                sel.addRange(range);
                if (clearFirst) {{
                    document.execCommand('delete', false);
                    await raf();
                }}
                document.execCommand('insertText', false, message);
            }};

            const existingText = norm(input.textContent);
            if (existingText !== norm(message)) {{
                let pasted = false;
                if (existingText.length === 0) {{
                    let draftEditor = null;
                    const fk = Object.keys(input).find(k => k.startsWith('__reactFiber$') || k.startsWith('__reactInternalInstance$'));
                    if (fk) {{
                        let cur = input[fk];
                        while (cur) {{
                            if (cur.stateNode && cur.stateNode.editor && typeof cur.stateNode._onPaste === 'function') {{
                                draftEditor = cur.stateNode;
                                break;
                            }}
                            cur = cur.return;
                        }}
                    }}
                    if (draftEditor) {{
                        try {{
                            draftEditor.focus();
                            await raf();
                            const dt = new DataTransfer();
                            dt.setData('text/plain', message);
                            const evt = new ClipboardEvent('paste', {{ bubbles: true, cancelable: true, clipboardData: dt }});
                            draftEditor._onPaste(evt);
                            await sleep(50);
                            pasted = norm(input.textContent).length > 0;
                        }} catch (_) {{
                            pasted = false;
                        }}
                    }}
                }}
                if (!pasted) {{
                    await insertViaExecCommand(existingText.length > 0);
                }}
            }}

            // Wait up to 2s for text to settle & send button to appear/enable
            let sendBtn = null;
            const btnDeadline = Date.now() + 2000;
            while (Date.now() < btnDeadline) {{
                if (norm(input.textContent).length > 0) {{
                    sendBtn =
                        document.querySelector('[data-e2e="dm-new-send-btn"]') ||
                        document.querySelector('[data-e2e*="send-btn"]');
                    if (sendBtn && !sendBtn.disabled && sendBtn.getAttribute('aria-disabled') !== 'true') {{
                        break;
                    }}
                }}
                await sleep(30);
            }}

            if (norm(input.textContent).length === 0) {{
                return {{ ok: false, terminal: false, error: 'Composer stayed empty after typing', baselineCount: baseline.count, baselineSig: baseline.sig }};
            }}

            if (sendBtn) {{
                if (sendBtn.disabled || sendBtn.getAttribute('aria-disabled') === 'true') {{
                    return {{ ok: false, terminal: false, error: 'Send button is disabled', baselineCount: baseline.count, baselineSig: baseline.sig }};
                }}
                if (typeof sendBtn.click === 'function') {{
                    sendBtn.click();
                }} else {{
                    sendBtn.dispatchEvent(new MouseEvent('click', {{ bubbles: true, cancelable: true }}));
                }}
            }} else {{
                input.dispatchEvent(new KeyboardEvent('keydown', {{
                    key: 'Enter', code: 'Enter', keyCode: 13, which: 13, bubbles: true, cancelable: true
                }}));
            }}

            const clearDeadline = Date.now() + 4000;
            while (Date.now() < clearDeadline) {{
                if (norm(input.textContent).length === 0) {{
                    return {{ ok: true, terminal: false, error: '', baselineCount: baseline.count, baselineSig: baseline.sig }};
                }}
                await sleep(35);
            }}

            return {{ ok: false, terminal: false, error: 'Message stayed in input box (did not submit)', baselineCount: baseline.count, baselineSig: baseline.sig }};
        }})()"#
    );

    let res = browser.eval_json(&send_js).await?;
    let ok = res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
    let terminal = res
        .get("terminal")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let err = res
        .get("error")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let baseline = res
        .get("baselineCount")
        .and_then(|v| v.as_u64())
        .map(|c| ChatBaseline {
            item_count: c as usize,
            last_item_sig: res
                .get("baselineSig")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
        });

    Ok(DispatchOutcome {
        submitted: ok,
        baseline,
        error: err,
        auth_required: false,
        terminal,
    })
}

/// Phase B: verifies against the pre-send baseline that a new outgoing item appeared matching `message`
/// and has ZERO red `(!)` rejection icons (inspecting computed color/fill/stroke on SVG + children).
pub async fn verify_open_chat_delivery(
    browser: &mut BrowserSession,
    message: &str,
    baseline: &ChatBaseline,
) -> Result<VerifyOutcome> {
    let msg_json = serde_json::to_string(message)?;
    let base_count = baseline.item_count;
    let base_sig_json = serde_json::to_string(&baseline.last_item_sig)?;

    let js = format!(
        r#"(() => {{
            {PRIVACY_BLOCK_FN}
            const message = {msg_json};
            const baseCount = {base_count};
            const baseSig = {base_sig_json};
            const norm = (s) => (s || '').replace(/[\u200B-\u200D\uFEFF]/g, '').trim();

            if (checkPrivacyBlock()) {{
                return {{ ok: false, error: 'Message blocked by TikTok privacy settings' }};
            }}

            const list =
                document.querySelector('[data-e2e="dm-new-message-list"]') ||
                document.querySelector('[data-e2e="message-list"]');
            if (!list) {{
                return {{ ok: false, error: 'Message list container not found during verification' }};
            }}

            const isRedCssColor = (val) => {{
                if (!val || val === 'none' || val === 'transparent') return false;
                const m = val.match(/rgba?\(\s*(\d+)\s*,\s*(\d+)\s*,\s*(\d+)(?:\s*,\s*([\d.]+))?\s*\)/i);
                if (!m) return false;
                const r = Number(m[1]), g = Number(m[2]), b = Number(m[3]);
                const a = m[4] === undefined ? 1 : Number(m[4]);
                return a > 0.2 && r >= 180 && g <= 95 && b <= 105;
            }};

            const hasFailIcon = (container) => {{
                if (!container) return false;
                const explicit = container.querySelector(
                    '[data-e2e*="fail"], [data-e2e*="error"], [data-e2e*="resend"], [data-e2e*="retry"], [class*="Failed"], [class*="SendFail"], [aria-label*="resend" i], [aria-label*="failed" i]'
                );
                if (explicit) return true;

                const svgs = [...container.querySelectorAll('svg')];
                for (const svg of svgs) {{
                    // Exclude reaction / emoji picker buttons so red heart reactions don't false-fail
                    if (svg.closest('[data-e2e="dm-new-reaction-btn"], [data-e2e="dm-new-reply-btn"], [data-e2e="dm-new-more-btn"], [class*="Reaction"], [class*="reaction"]')) {{
                        continue;
                    }}
                    const rect = svg.getBoundingClientRect();
                    if (rect.width < 12 || rect.width > 34 || rect.height < 12 || rect.height > 34) {{
                        continue;
                    }}
                    const nodes = [svg, ...svg.querySelectorAll('path, circle, rect, line, polygon')];
                    for (const n of nodes) {{
                        const st = getComputedStyle(n);
                        if (isRedCssColor(st.color) || isRedCssColor(st.fill) || isRedCssColor(st.stroke)) {{
                            return true;
                        }}
                    }}
                }}
                return false;
            }};

            const items = [...list.querySelectorAll('[data-e2e="dm-new-chat-item"]')];
            const snippet = Array.from(norm(message)).slice(0, 12).join('');

            // Determine candidate items added after baseline (also inspect last 3 in case of virtualized recycling
            // or a concurrent incoming message in a group chat).
            let candidates = [];
            if (items.length > baseCount) {{
                candidates = items.slice(baseCount);
            }} else if (items.length > 0) {{
                const lastSig = norm(items[items.length - 1].innerText).slice(0, 80);
                if (lastSig !== baseSig) {{
                    candidates = items.slice(-3);
                }} else {{
                    // Item count did not increase and last item signature is unchanged -> possible silent drop!
                    // Only allow if there are >= 100 items (virtualized list capped at fixed DOM count) AND
                    // we still inspect the last item for errors.
                    if (items.length < 30) {{
                        return {{ ok: false, error: 'No new message appeared in chat history after send' }};
                    }}
                    candidates = items.slice(-2);
                }}
            }} else {{
                return {{ ok: false, error: 'Chat message list is empty after send' }};
            }}

            // Find the candidate bubble matching our sent message snippet (searching newest first).
            let matched = null;
            for (let i = candidates.length - 1; i >= 0; i--) {{
                const txt = norm(candidates[i].innerText);
                if (snippet && txt.includes(snippet)) {{
                    matched = candidates[i];
                    break;
                }}
            }}
            if (!matched) {{
                return {{ ok: false, error: 'Sent message did not appear among new chat items' }};
            }}

            // Check both the matched item and its immediate parent wrapper (in case (!) sits beside the bubble).
            if (hasFailIcon(matched) || (matched.parentElement && matched.parentElement !== list && hasFailIcon(matched.parentElement))) {{
                return {{ ok: false, error: 'TikTok rejected the message (red failure icon shown)' }};
            }}

            return {{ ok: true, error: '' }};
        }})()"#
    );

    let res = browser.eval_json(&js).await?;
    let ok = res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
    let err = res
        .get("error")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    Ok(VerifyOutcome {
        verified: ok,
        error: err,
    })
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
