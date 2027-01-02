use anyhow::{Context, Result, anyhow};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

#[cfg(target_os = "windows")]
use crate::job_object;

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Debug, Deserialize)]
struct CdpTarget {
    #[serde(rename = "type")]
    target_type: String,
    #[serde(rename = "webSocketDebuggerUrl")]
    ws_url: Option<String>,
}

/// Lightweight frame header check so unsolicited CDP events don't trigger full DOM JSON parsing.
#[derive(Debug, Deserialize)]
struct CdpIdHeader {
    id: Option<u64>,
}

#[cfg(unix)]
mod unix_pgroup {
    const SIGKILL: i32 = 9;

    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }

    /// Ends the browser with all its helper processes. That also matters after the browser itself
    /// has exited, because a helper can stay behind and keep the profile in use.
    pub struct ProcessGroupGuard(i32);

    impl ProcessGroupGuard {
        pub fn new(pid: u32) -> Option<Self> {
            i32::try_from(pid).ok().filter(|&p| p > 0).map(Self)
        }

        pub fn kill_group(&mut self) {
            if self.0 > 0 {
                unsafe {
                    kill(-self.0, SIGKILL);
                }
                self.0 = 0;
            }
        }
    }

    impl Drop for ProcessGroupGuard {
        fn drop(&mut self) {
            self.kill_group();
        }
    }
}

#[cfg(target_os = "linux")]
fn linux_needs_no_sandbox() -> bool {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    if let Ok(val) = std::env::var("TIKTOK_STREAK_NO_SANDBOX") {
        match val.trim().to_ascii_lowercase().as_str() {
            "0" | "false" | "no" | "off" => return false,
            "1" | "true" | "yes" | "on" => return true,
            _ => {}
        }
    }
    if Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists() {
        return true;
    }
    unsafe { geteuid() == 0 }
}

/// Has Linux end the browser also when this program is killed in a way that it can't react to.
#[cfg(target_os = "linux")]
fn end_with_this_program(cmd: &mut Command) {
    const PR_SET_PDEATHSIG: i32 = 1;
    const SIGKILL: usize = 9;
    unsafe extern "C" {
        fn prctl(option: i32, ...) -> i32;
        fn getppid() -> i32;
    }
    let parent = std::process::id();
    // Only these two calls run between fork and exec, and both are safe there
    unsafe {
        cmd.pre_exec(move || {
            prctl(PR_SET_PDEATHSIG, SIGKILL, 0usize, 0usize, 0usize);
            // Killed before the line above
            if u32::try_from(getppid()) != Ok(parent) {
                return Err(std::io::ErrorKind::Interrupted.into());
            }
            Ok(())
        });
    }
}

/// Low-level CDP WebSocket connection (decoupled from browser process for testability).
pub struct CdpConn {
    ws: WsStream,
    next_id: u64,
}

impl CdpConn {
    pub async fn connect(ws_url: &str) -> Result<Self> {
        let (ws, _) = timeout(Duration::from_secs(10), connect_async(ws_url))
            .await
            .with_context(|| format!("Timed out connecting CDP WebSocket at {ws_url}"))?
            .with_context(|| format!("Failed to connect CDP WebSocket at {ws_url}"))?;
        Ok(Self { ws, next_id: 1 })
    }

    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.call_with_timeout(method, params, Duration::from_secs(20))
            .await
    }

    pub async fn call_with_timeout(
        &mut self,
        method: &str,
        params: Value,
        wait: Duration,
    ) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;

        let req = json!({
            "id": id,
            "method": method,
            "params": params
        });
        timeout(
            Duration::from_secs(5),
            self.ws.send(Message::Text(req.to_string().into())),
        )
        .await
        .with_context(|| format!("CDP send timeout for {method}"))?
        .with_context(|| format!("CDP send failed for {method}"))?;

        timeout(wait, async {
            while let Some(frame) = self.ws.next().await {
                let msg = frame.with_context(|| format!("CDP read failed during {method}"))?;
                let txt = match msg {
                    Message::Text(t) => t,
                    Message::Close(_) => {
                        return Err(anyhow!("CDP WebSocket closed while waiting for {method}"));
                    }
                    _ => continue,
                };
                // Cheaply filter out unsolicited CDP events before full Value parse.
                let Ok(header) = serde_json::from_str::<CdpIdHeader>(&txt) else {
                    continue;
                };
                if header.id != Some(id) {
                    continue;
                }
                let v: Value = serde_json::from_str(&txt)
                    .with_context(|| format!("Invalid JSON in CDP response for {method}"))?;
                if let Some(err) = v.get("error") {
                    return Err(anyhow!("CDP error in {method}: {err}"));
                }
                return Ok(v.get("result").cloned().unwrap_or(Value::Null));
            }
            Err(anyhow!("CDP WebSocket closed while waiting for {method}"))
        })
        .await
        .with_context(|| format!("CDP timeout waiting for {method}"))?
    }

    /// Sends multiple CDP requests back-to-back in one WebSocket flush (1 RTT instead of N)
    /// and returns results in the exact order of `calls`.
    pub async fn call_batch(
        &mut self,
        calls: &[(&str, Value)],
        wait: Duration,
    ) -> Result<Vec<Value>> {
        if calls.is_empty() {
            return Ok(Vec::new());
        }
        let mut expected = std::collections::HashMap::with_capacity(calls.len());
        for (idx, (method, params)) in calls.iter().enumerate() {
            let id = self.next_id;
            self.next_id += 1;
            let req = json!({
                "id": id,
                "method": method,
                "params": params
            });
            timeout(
                Duration::from_secs(5),
                self.ws.feed(Message::Text(req.to_string().into())),
            )
            .await
            .with_context(|| format!("CDP feed timeout for {method}"))?
            .with_context(|| format!("CDP feed failed for {method}"))?;
            expected.insert(id, (idx, *method));
        }
        timeout(Duration::from_secs(5), self.ws.flush())
            .await
            .context("CDP batch flush timeout")?
            .context("CDP batch flush failed")?;

        let mut results: Vec<Option<Value>> = vec![None; calls.len()];
        let mut remaining = calls.len();

        timeout(wait, async {
            while remaining > 0 {
                let Some(frame) = self.ws.next().await else {
                    return Err(anyhow!("CDP WebSocket closed during batched call"));
                };
                let msg = frame.context("CDP read failed during batched call")?;
                let txt = match msg {
                    Message::Text(t) => t,
                    Message::Close(_) => {
                        return Err(anyhow!("CDP WebSocket closed during batched call"));
                    }
                    _ => continue,
                };
                let Ok(header) = serde_json::from_str::<CdpIdHeader>(&txt) else {
                    continue;
                };
                let Some(id) = header.id else {
                    continue;
                };
                let Some((idx, method)) = expected.remove(&id) else {
                    continue;
                };
                let v: Value = serde_json::from_str(&txt)
                    .with_context(|| format!("Invalid JSON in CDP response for {method}"))?;
                if let Some(err) = v.get("error") {
                    return Err(anyhow!("CDP error in {method}: {err}"));
                }
                results[idx] = Some(v.get("result").cloned().unwrap_or(Value::Null));
                remaining -= 1;
            }
            Ok(())
        })
        .await
        .context("CDP timeout waiting for batched call")??;

        Ok(results
            .into_iter()
            .map(|r| r.unwrap_or(Value::Null))
            .collect())
    }

    pub async fn close(&mut self) {
        let _ = timeout(Duration::from_secs(1), self.ws.close(None)).await;
    }
}

pub struct BrowserSession {
    child: Child,
    conn: CdpConn,
    #[cfg(target_os = "windows")]
    _job: Option<job_object::JobGuard>,
    #[cfg(unix)]
    _pgroup: Option<unix_pgroup::ProcessGroupGuard>,
    exited: bool,
}

impl BrowserSession {
    pub async fn launch(
        profile_dir: &Path,
        headless: bool,
        browser_override: Option<&str>,
        block_media: bool,
    ) -> Result<Self> {
        let browser = find_browser(browser_override)?;
        let abs_profile = std::path::absolute(profile_dir).with_context(|| {
            format!(
                "Failed to resolve absolute profile path for {}",
                profile_dir.display()
            )
        })?;
        let mut new_dir = std::fs::DirBuilder::new();
        new_dir.recursive(true);
        // It will hold the session
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut new_dir, 0o700);
        new_dir
            .create(&abs_profile)
            .with_context(|| format!("Failed to create profile dir {}", abs_profile.display()))?;

        #[cfg(unix)]
        remove_foreign_profile_lock(&abs_profile);

        // The browser picks a free port itself and writes it here once it listens. Knocking on a
        // port until it opens costs half a second per try on Windows.
        let port_file = abs_profile.join("DevToolsActivePort");
        let _ = std::fs::remove_file(&port_file);
        let mut user_data_dir = OsString::from("--user-data-dir=");
        user_data_dir.push(&abs_profile);
        let mut cmd = Command::new(&browser);
        cmd.arg("--remote-debugging-port=0")
            .arg(user_data_dir)
            .arg("--window-size=1920,1080")
            .arg("--disable-blink-features=AutomationControlled")
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-background-networking")
            .arg("--disable-background-timer-throttling")
            .arg("--disable-renderer-backgrounding")
            .arg("--disable-backgrounding-occluded-windows")
            .arg("--disable-breakpad")
            .arg("--disable-crash-reporter")
            .arg("--disable-domain-reliability")
            .arg("--disable-client-side-phishing-detection")
            .arg("--disable-hang-monitor")
            .arg("--no-pings")
            .arg("--disable-component-update")
            .arg("--disable-default-apps")
            .arg("--disable-extensions")
            .arg("--disable-sync")
            .arg("--mute-audio")
            .arg("--disable-features=Translate,OptimizationHints,MediaRouter,CalculateNativeWinOcclusion")
            .arg("about:blank")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        if headless {
            cmd.arg("--headless=new").arg("--disable-gpu");
        }

        #[cfg(target_os = "linux")]
        {
            // The desktop's keyring is locked or missing in a scheduled run, and cookies saved with
            // it can't be read then
            cmd.arg("--password-store=basic");
            if linux_needs_no_sandbox() {
                cmd.arg("--no-sandbox").arg("--disable-dev-shm-usage");
            }
        }

        #[cfg(unix)]
        cmd.process_group(0);
        #[cfg(target_os = "linux")]
        end_with_this_program(&mut cmd);

        let mut child = cmd
            .spawn()
            .with_context(|| format!("Failed to launch browser at {}", browser.display()))?;

        #[cfg(target_os = "windows")]
        let job = child.id().and_then(job_object::JobGuard::attach);
        #[cfg(unix)]
        let pgroup = child.id().and_then(unix_pgroup::ProcessGroupGuard::new);

        // On an error the guards above end the browser
        let ws_url = wait_for_page_ws_url(&port_file, &mut child).await?;
        let conn = CdpConn::connect(&ws_url).await?;

        let mut session = Self {
            child,
            conn,
            #[cfg(target_os = "windows")]
            _job: job,
            #[cfg(unix)]
            _pgroup: pgroup,
            exited: false,
        };

        // Pipeline viewport setup + optional zero-buffer asset blocking in 1 single WebSocket RTT.
        // Page.enable and Runtime.enable are intentionally omitted to avoid unsolicited event flooding.
        let mut init_calls: Vec<(&str, Value)> = vec![(
            "Emulation.setDeviceMetricsOverride",
            json!({
                "width": 1920,
                "height": 1080,
                "deviceScaleFactor": 1,
                "mobile": false
            }),
        )];
        if block_media {
            init_calls.push((
                "Network.enable",
                json!({
                    "maxTotalBufferSize": 0,
                    "maxResourceBufferSize": 0,
                    "maxPostDataSize": 0
                }),
            ));
            init_calls.push((
                "Network.setBlockedURLs",
                json!({
                    "urls": [
                        "*.mp4",
                        "*.m4v",
                        "*.webm",
                        "*.mp3",
                        "*.ogg",
                        "*.wav",
                        "*.woff",
                        "*.woff2",
                        "*.ttf",
                        "*.otf",
                        "*.eot",
                        "*.ico",
                        "*.jpg",
                        "*.jpeg",
                        "*.png",
                        "*.webp",
                        "*.gif",
                        "*.avif",
                        "*.heic",
                        "*webcast.tiktok.com*",
                        "*mcs*.tiktok.com*",
                        "*mon*.tiktok.com*",
                        "*analytics.tiktok.com*",
                        "*doubleclick.net*",
                        "*googlesyndication.com*"
                    ]
                }),
            ));
        }
        let _ = session
            .conn
            .call_batch(&init_calls, Duration::from_secs(10))
            .await;

        Ok(session)
    }

    pub async fn navigate(&mut self, url: &str) -> Result<()> {
        let res = self
            .conn
            .call("Page.navigate", json!({ "url": url }))
            .await?;
        if let Some(err) = res.get("errorText").and_then(|v| v.as_str()) {
            return Err(anyhow!("Navigation to {url} failed: {err}"));
        }
        Ok(())
    }

    pub async fn eval_json(&mut self, expression: &str) -> Result<Value> {
        self.eval_json_with_timeout(expression, Duration::from_secs(20))
            .await
    }

    pub async fn eval_json_with_timeout(
        &mut self,
        expression: &str,
        wait: Duration,
    ) -> Result<Value> {
        let res = self
            .conn
            .call_with_timeout(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "returnByValue": true,
                    "awaitPromise": true
                }),
                wait,
            )
            .await?;

        if let Some(exc) = res.get("exceptionDetails") {
            let desc = exc
                .pointer("/exception/description")
                .or_else(|| exc.get("text"))
                .and_then(|v| v.as_str())
                .unwrap_or("JS exception");
            return Err(anyhow!("JS evaluation error: {desc}"));
        }

        Ok(res.pointer("/result/value").cloned().unwrap_or(Value::Null))
    }

    pub async fn has_tiktok_session(&mut self) -> Result<bool> {
        Ok(self.tiktok_session().await?.is_some())
    }

    /// Value of the unexpired TikTok session cookie, if there is one.
    pub async fn tiktok_session(&mut self) -> Result<Option<String>> {
        let res = self
            .conn
            .call(
                "Network.getCookies",
                json!({ "urls": ["https://www.tiktok.com", "https://tiktok.com"] }),
            )
            .await?;
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        Ok(session_cookie(&res, now_secs))
    }

    pub fn is_browser_exited(&mut self) -> bool {
        self.exited = self.exited || matches!(self.child.try_wait(), Ok(Some(_)));
        self.exited
    }

    /// Asks the browser to close, which saves its cookies, and tells whether it did. One that hangs
    /// is ended, after a longer wait if `has_new_login`.
    pub async fn close(mut self, has_new_login: bool) -> bool {
        if self.exited {
            return true;
        }
        let wait = Duration::from_secs(if has_new_login { 10 } else { 5 });
        let _ = timeout(
            Duration::from_millis(1500),
            self.conn.call("Browser.close", json!({})),
        )
        .await;
        let _ = timeout(Duration::from_millis(80), self.conn.close()).await;
        self.exited = matches!(timeout(wait, self.child.wait()).await, Ok(Ok(_)));
        if !self.exited {
            let _ = timeout(Duration::from_secs(1), self.child.kill()).await;
        }
        self.exited
        // Dropping the job or the process group ends whatever is left
    }
}

fn session_cookie(cookies: &Value, now_secs: f64) -> Option<String> {
    let is_valid = |c: &&Value| {
        // A cookie without an end, or with -1, lasts as long as the browser keeps it
        let end = c["expires"].as_f64().unwrap_or(-1.0);
        c["name"] == "sessionid"
            && c["value"].as_str().is_some_and(|v| !v.is_empty())
            && (end <= 0.0 || end > now_secs)
    };
    let found = cookies["cookies"].as_array()?.iter().find(is_valid)?;
    found["value"].as_str().map(str::to_string)
}

/// Chrome refuses a profile whose `SingletonLock` names another computer. That is what a killed
/// browser leaves behind when `.profile` is copied to a server or its container is recreated.
/// A lock from this computer is left alone, because Chrome checks that one itself.
#[cfg(unix)]
fn remove_foreign_profile_lock(profile: &Path) {
    unsafe extern "C" {
        fn gethostname(name: *mut std::ffi::c_char, len: usize) -> i32;
    }
    let mut buf = [0u8; 256];
    if unsafe { gethostname(buf.as_mut_ptr().cast(), buf.len() - 1) } != 0 {
        return;
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(0);
    if len == 0 {
        return;
    }
    let host = String::from_utf8_lossy(&buf[..len]);

    // The lock is a symlink to `<hostname>-<pid>`
    let Ok(owner) = std::fs::read_link(profile.join("SingletonLock")) else {
        return;
    };
    let owner = owner.to_string_lossy();
    if owner.rsplit_once('-').is_some_and(|(h, _)| h != host) {
        for name in ["SingletonLock", "SingletonSocket", "SingletonCookie"] {
            let _ = std::fs::remove_file(profile.join(name));
        }
    }
}

pub fn is_valid_local_ws_url(ws_url: &str, port: u16) -> bool {
    let prefix_ip = format!("ws://127.0.0.1:{port}/");
    let prefix_host = format!("ws://localhost:{port}/");
    ws_url.starts_with(&prefix_ip) || ws_url.starts_with(&prefix_host)
}

/// Minimal zero-TLS HTTP/1.1 GET on 127.0.0.1 for CDP `/json/list` discovery.
/// Respects `Content-Length` (no EOF wait), decodes `Transfer-Encoding: chunked` cleanly,
/// verifies HTTP 200, and enforces a single overall timeout + 256 KiB response cap.
async fn fetch_local_json_list(port: u16) -> Result<Vec<CdpTarget>> {
    timeout(Duration::from_millis(1500), async {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
        let req = format!(
            "GET /json/list HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await?;

        let mut buf = Vec::with_capacity(2048);
        let mut chunk = [0u8; 2048];
        const MAX_BYTES: usize = 256 * 1024;
        let mut header_end: Option<usize> = None;
        let mut content_length: Option<usize> = None;
        let mut is_chunked = false;

        loop {
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            if buf.len() + n > MAX_BYTES {
                return Err(anyhow!("CDP /json/list response exceeded 256 KiB"));
            }
            buf.extend_from_slice(&chunk[..n]);

            if header_end.is_none()
                && let Some(pos) = find_header_end(&buf)
            {
                header_end = Some(pos);
                let hdrs = String::from_utf8_lossy(&buf[..pos]);
                for line in hdrs.lines().skip(1) {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            let parsed = v.trim().parse::<usize>().ok();
                            if let Some(len) = parsed {
                                if len > MAX_BYTES {
                                    return Err(anyhow!("CDP Content-Length exceeds 256 KiB"));
                                }
                                content_length = Some(len);
                            }
                        } else if k.trim().eq_ignore_ascii_case("transfer-encoding")
                            && v.to_ascii_lowercase().contains("chunked")
                        {
                            is_chunked = true;
                        }
                    }
                }
            }

            if let (Some(h_end), Some(c_len)) = (header_end, content_length)
                && let Some(total) = h_end.checked_add(4).and_then(|v| v.checked_add(c_len))
                && buf.len() >= total
            {
                break;
            }
            if is_chunked
                && let Some(h_end) = header_end
                && decode_chunked_body(&buf[h_end + 4..]).is_ok()
            {
                break;
            }
        }

        let h_end = header_end.ok_or_else(|| anyhow!("Malformed HTTP response from CDP"))?;
        let headers = String::from_utf8_lossy(&buf[..h_end]);
        let status_line = headers.lines().next().unwrap_or_default();
        if status_line.split_whitespace().nth(1) != Some("200") {
            return Err(anyhow!(
                "Unexpected CDP /json/list HTTP status: {status_line}"
            ));
        }

        let raw_body = &buf[h_end + 4..];
        let body_bytes = if is_chunked {
            decode_chunked_body(raw_body)?
        } else if let Some(c_len) = content_length {
            raw_body[..c_len.min(raw_body.len())].to_vec()
        } else {
            raw_body.to_vec()
        };

        Ok(serde_json::from_slice(&body_bytes)?)
    })
    .await
    .map_err(|_| anyhow!("Timed out fetching CDP /json/list"))?
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn decode_chunked_body(mut input: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let crlf = input
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| anyhow!("Malformed chunked encoding (missing size CRLF)"))?;
        let size_str = std::str::from_utf8(&input[..crlf])?
            .split(';')
            .next()
            .unwrap_or_default()
            .trim();
        let size = usize::from_str_radix(size_str, 16)
            .with_context(|| format!("Invalid chunk size {size_str:?}"))?;
        input = &input[crlf + 2..];
        if size == 0 {
            if !input.starts_with(b"\r\n") {
                return Err(anyhow!("Incomplete chunked terminator"));
            }
            break;
        }
        let needed = size
            .checked_add(2)
            .ok_or_else(|| anyhow!("Chunk size overflow"))?;
        if input.len() < needed {
            return Err(anyhow!("Truncated chunked body"));
        }
        if &input[size..size + 2] != b"\r\n" {
            return Err(anyhow!("Missing CRLF after chunk payload"));
        }
        out.extend_from_slice(&input[..size]);
        input = &input[needed..];
    }
    Ok(out)
}

async fn wait_for_page_ws_url(port_file: &Path, child: &mut Child) -> Result<String> {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(anyhow!(
                "Browser exited immediately with status {status}. Close any existing browser using the same .profile directory."
            ));
        }

        if let Some(port) = read_port(port_file)
            && let Ok(targets) = fetch_local_json_list(port).await
            && let Some(ws) = targets
                .into_iter()
                .find(|t| t.target_type == "page")
                .and_then(|t| t.ws_url)
        {
            if is_valid_local_ws_url(&ws, port) {
                return Ok(ws);
            }
            return Err(anyhow!("Rejected non-loopback CDP WebSocket URL: {ws}"));
        }
        sleep(Duration::from_millis(5)).await;
    }

    Err(anyhow!("Timed out waiting for the browser to start"))
}

/// The port in the browser's `DevToolsActivePort` file, once it is written in full.
fn read_port(port_file: &Path) -> Option<u16> {
    let text = std::fs::read_to_string(port_file).ok()?;
    let (port, _) = text.split_once('\n')?;
    port.trim().parse().ok().filter(|port| *port > 0)
}

/// The browser that is set in the environment, as (name, value).
pub fn browser_from_env() -> Option<(&'static str, String)> {
    ["TIKTOK_STREAK_BROWSER", "CHROME_BIN", "CHROMIUM_BIN"]
        .into_iter()
        .filter_map(|key| Some((key, std::env::var(key).ok()?.trim().to_string())))
        .find(|(_, value)| !value.is_empty())
}

pub fn find_browser(override_path: Option<&str>) -> Result<PathBuf> {
    if let Some(p) = override_path {
        let path = PathBuf::from(p);
        if path.is_file() {
            return Ok(path);
        }
        return Err(anyhow!("Configured browser_path is not a file: {p}"));
    }

    if let Some((key, value)) = browser_from_env() {
        let path = PathBuf::from(&value);
        if path.is_file() {
            return Ok(path);
        }
        return Err(anyhow!("{key} is set to {value}, which is not a file"));
    }

    #[cfg(target_os = "windows")]
    let candidates: Vec<PathBuf> = {
        let mut list = Vec::new();
        for env_key in ["ProgramFiles", "ProgramFiles(x86)", "LocalAppData"] {
            if let Ok(base) = std::env::var(env_key) {
                let b = PathBuf::from(base);
                list.push(b.join(r"Google\Chrome\Application\chrome.exe"));
                list.push(b.join(r"Microsoft\Edge\Application\msedge.exe"));
                list.push(b.join(r"BraveSoftware\Brave-Browser\Application\brave.exe"));
            }
        }
        list
    };

    #[cfg(target_os = "macos")]
    let candidates: Vec<PathBuf> = {
        let mut list = vec![
            PathBuf::from("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
            PathBuf::from("/Applications/Chromium.app/Contents/MacOS/Chromium"),
            PathBuf::from("/Applications/Brave Browser.app/Contents/MacOS/Brave Browser"),
            PathBuf::from("/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"),
            PathBuf::from(
                "/Applications/Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary",
            ),
        ];
        if let Ok(home) = std::env::var("HOME") {
            let h = PathBuf::from(home).join("Applications");
            list.push(h.join("Google Chrome.app/Contents/MacOS/Google Chrome"));
            list.push(h.join("Chromium.app/Contents/MacOS/Chromium"));
            list.push(h.join("Brave Browser.app/Contents/MacOS/Brave Browser"));
            list.push(h.join("Microsoft Edge.app/Contents/MacOS/Microsoft Edge"));
        }
        list
    };

    #[cfg(all(unix, not(target_os = "macos")))]
    let candidates: Vec<PathBuf> = {
        let mut list = vec![
            PathBuf::from("/usr/bin/google-chrome"),
            PathBuf::from("/usr/bin/google-chrome-stable"),
            PathBuf::from("/usr/bin/chromium"),
            PathBuf::from("/usr/bin/chromium-browser"),
            PathBuf::from("/usr/bin/brave-browser"),
            PathBuf::from("/usr/bin/microsoft-edge"),
            PathBuf::from("/usr/bin/microsoft-edge-stable"),
            PathBuf::from("/snap/bin/chromium"),
            PathBuf::from("/usr/local/bin/chromium"),
        ];
        if let Some(path_var) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_var) {
                for bin in [
                    "google-chrome",
                    "google-chrome-stable",
                    "chromium",
                    "chromium-browser",
                    "brave-browser",
                    "microsoft-edge",
                ] {
                    list.push(dir.join(bin));
                }
            }
        }
        list
    };

    for c in candidates {
        if c.is_file() {
            return Ok(c);
        }
    }

    Err(anyhow!(
        "Could not find Chrome/Edge/Chromium/Brave automatically. Set `behavior.browser_path` in config.toml or `CHROME_BIN`."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener as TokioListener;
    use tokio_tungstenite::accept_async;

    #[test]
    fn validates_loopback_ws_urls_and_rejects_directories() {
        assert!(is_valid_local_ws_url(
            "ws://127.0.0.1:9222/devtools/page/1",
            9222
        ));
        assert!(is_valid_local_ws_url(
            "ws://localhost:9222/devtools/page/1",
            9222
        ));
        assert!(!is_valid_local_ws_url(
            "ws://127.0.0.1:9999/devtools/page/1",
            9222
        ));
        assert!(!is_valid_local_ws_url(
            "ws://evil.com:9222/devtools/page/1",
            9222
        ));

        let temp_dir = std::env::temp_dir();
        assert!(find_browser(Some(temp_dir.to_str().unwrap())).is_err());
    }

    #[tokio::test]
    async fn cdp_conn_correlates_ids_ignores_events_handles_errors_and_timeouts() {
        let listener = TokioListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();

            // Send unsolicited CDP event and malformed text frame first
            ws.send(Message::Text(
                json!({"method": "Network.requestWillBeSent", "params": {}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text("not json".into())).await.unwrap();

            // Call #1 -> success
            if let Some(Ok(Message::Text(txt))) = ws.next().await {
                let req: Value = serde_json::from_str(&txt).unwrap();
                let id = req["id"].as_u64().unwrap();
                ws.send(Message::Text(
                    json!({"id": id, "result": {"ok": 42}}).to_string().into(),
                ))
                .await
                .unwrap();
            }

            // Call #2 -> CDP error
            if let Some(Ok(Message::Text(txt))) = ws.next().await {
                let req: Value = serde_json::from_str(&txt).unwrap();
                let id = req["id"].as_u64().unwrap();
                ws.send(Message::Text(
                    json!({"id": id, "error": {"code": -32000, "message": "boom"}})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
            }

            // Call #3 -> intentionally stall to trigger client timeout
            let _ = ws.next().await;
            sleep(Duration::from_millis(300)).await;
        });

        let mut conn = CdpConn::connect(&format!("ws://{addr}")).await.unwrap();
        let ok = conn.call("Runtime.evaluate", json!({})).await.unwrap();
        assert_eq!(ok["ok"], 42);

        assert!(conn.call("Runtime.evaluate", json!({})).await.is_err());

        let timed_out = conn
            .call_with_timeout("Runtime.evaluate", json!({}), Duration::from_millis(80))
            .await;
        assert!(timed_out.is_err());

        conn.close().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn fetch_local_json_list_enforces_status_200_and_size_cap() {
        // 1. 200 OK returns targets
        let ok_listener = TokioListener::bind("127.0.0.1:0").await.unwrap();
        let ok_port = ok_listener.local_addr().unwrap().port();
        let s1 = tokio::spawn(async move {
            let (mut sock, _) = ok_listener.accept().await.unwrap();
            let mut buf = [0u8; 256];
            let _ = sock.read(&mut buf).await;
            let body = format!(
                r#"[{{"type":"page","webSocketDebuggerUrl":"ws://127.0.0.1:{ok_port}/devtools/page/1"}}]"#
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });
        let targets = fetch_local_json_list(ok_port).await.unwrap();
        assert_eq!(targets.len(), 1);
        s1.await.unwrap();

        // 2. Chunked Transfer-Encoding decodes cleanly
        let chunk_listener = TokioListener::bind("127.0.0.1:0").await.unwrap();
        let chunk_port = chunk_listener.local_addr().unwrap().port();
        let s_chunk = tokio::spawn(async move {
            let (mut sock, _) = chunk_listener.accept().await.unwrap();
            let mut buf = [0u8; 256];
            let _ = sock.read(&mut buf).await;
            let part1 =
                format!(r#"[{{"type":"page","webSocketDebuggerUrl":"ws://127.0.0.1:{chunk_port}/"#);
            let part2 = r#"devtools/page/2"}]"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{part1}\r\n{:x}\r\n{part2}\r\n0\r\n\r\n",
                part1.len(),
                part2.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });
        let chunked_targets = fetch_local_json_list(chunk_port).await.unwrap();
        assert_eq!(chunked_targets.len(), 1);
        s_chunk.await.unwrap();

        // 3. Non-200 status is rejected (even if "200" appears in the reason phrase)
        let err_listener = TokioListener::bind("127.0.0.1:0").await.unwrap();
        let err_port = err_listener.local_addr().unwrap().port();
        let s2 = tokio::spawn(async move {
            let (mut sock, _) = err_listener.accept().await.unwrap();
            let mut buf = [0u8; 256];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 500 Internal Error 200\r\nContent-Length: 2\r\n\r\n[]")
                .await;
        });
        assert!(fetch_local_json_list(err_port).await.is_err());
        s2.await.unwrap();

        // 4. Content-Length > 256 KiB is rejected
        let cl_listener = TokioListener::bind("127.0.0.1:0").await.unwrap();
        let cl_port = cl_listener.local_addr().unwrap().port();
        let s3 = tokio::spawn(async move {
            let (mut sock, _) = cl_listener.accept().await.unwrap();
            let mut buf = [0u8; 256];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 300000\r\n\r\n[]")
                .await;
        });
        assert!(fetch_local_json_list(cl_port).await.is_err());
        s3.await.unwrap();

        // 5. Streaming body > 256 KiB without Content-Length is rejected
        let big_listener = TokioListener::bind("127.0.0.1:0").await.unwrap();
        let big_port = big_listener.local_addr().unwrap().port();
        let s4 = tokio::spawn(async move {
            let (mut sock, _) = big_listener.accept().await.unwrap();
            let mut buf = [0u8; 256];
            let _ = sock.read(&mut buf).await;
            let _ = sock.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await;
            let pad = vec![b' '; 64 * 1024];
            for _ in 0..5 {
                if sock.write_all(&pad).await.is_err() {
                    return;
                }
            }
            let _ = sock.write_all(b"[]").await;
        });
        assert!(fetch_local_json_list(big_port).await.is_err());
        s4.await.unwrap();
    }

    #[tokio::test]
    async fn cdp_conn_call_batch_preserves_order_and_ignores_events() {
        let listener = TokioListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();

            // Read 2 pipelined requests, then answer out of order (id2 first, then event, then id1)
            let req1: Value = match ws.next().await.unwrap().unwrap() {
                Message::Text(t) => serde_json::from_str(&t).unwrap(),
                _ => panic!("expected text"),
            };
            let req2: Value = match ws.next().await.unwrap().unwrap() {
                Message::Text(t) => serde_json::from_str(&t).unwrap(),
                _ => panic!("expected text"),
            };
            let id1 = req1["id"].as_u64().unwrap();
            let id2 = req2["id"].as_u64().unwrap();

            ws.send(Message::Text(
                json!({"id": id2, "result": {"step": "second"}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({"method": "Network.loadingFinished", "params": {}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({"id": id1, "result": {"step": "first"}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        });

        let mut conn = CdpConn::connect(&format!("ws://{addr}")).await.unwrap();
        assert!(
            conn.call_batch(&[], Duration::from_secs(1))
                .await
                .unwrap()
                .is_empty()
        );

        let res = conn
            .call_batch(
                &[
                    ("Emulation.setDeviceMetricsOverride", json!({})),
                    ("Network.enable", json!({})),
                ],
                Duration::from_secs(5),
            )
            .await
            .unwrap();
        assert_eq!(res.len(), 2);
        assert_eq!(res[0]["step"], "first");
        assert_eq!(res[1]["step"], "second");

        conn.close().await;
        server.await.unwrap();

        // Error and mid-batch disconnect cases
        let err_listener = TokioListener::bind("127.0.0.1:0").await.unwrap();
        let err_addr = err_listener.local_addr().unwrap();
        let err_server = tokio::spawn(async move {
            let (stream, _) = err_listener.accept().await.unwrap();
            let mut ws = accept_async(stream).await.unwrap();
            if let Some(Ok(Message::Text(t))) = ws.next().await {
                let req: Value = serde_json::from_str(&t).unwrap();
                let id = req["id"].as_u64().unwrap();
                let _ = ws
                    .send(Message::Text(
                        json!({"id": id, "error": {"code": -32000, "message": "denied"}})
                            .to_string()
                            .into(),
                    ))
                    .await;
            }
        });
        let mut err_conn = CdpConn::connect(&format!("ws://{err_addr}")).await.unwrap();
        assert!(
            err_conn
                .call_batch(&[("Network.enable", json!({}))], Duration::from_secs(2))
                .await
                .is_err()
        );
        err_conn.close().await;
        err_server.await.unwrap();
    }

    #[test]
    fn only_a_cookie_that_has_not_ended_is_a_session() {
        let cookie = |name: &str, value: &str, end: Value| json!({ "cookies": [{ "name": name, "value": value, "expires": end }] });
        for (cookies, expected) in [
            (cookie("sessionid", "x", json!(1001.5)), Some("x")),
            (cookie("sessionid", "x", json!(-1)), Some("x")),
            (cookie("sessionid", "x", Value::Null), Some("x")),
            (cookie("sessionid", "x", json!(999)), None),
            (cookie("sessionid", "", json!(1001)), None),
            (cookie("other", "x", json!(1001)), None),
            (json!({}), None),
        ] {
            let found = session_cookie(&cookies, 1000.0);
            assert_eq!(found.as_deref(), expected, "{cookies}");
        }
    }

    #[test]
    fn the_port_is_read_once_the_browser_has_written_it_in_full() {
        let file = std::env::temp_dir().join(format!("ts_port_{}", std::process::id()));
        for (text, port) in [
            ("", None),
            ("412", None),
            ("41234\n/x", Some(41234)),
            ("0\n", None),
        ] {
            std::fs::write(&file, text).unwrap();
            assert_eq!(read_port(&file), port, "{text:?}");
        }
        std::fs::remove_file(&file).unwrap();
        assert_eq!(read_port(&file), None);
    }

    #[cfg(unix)]
    #[test]
    fn removes_only_profile_locks_from_other_computers() {
        use std::os::unix::fs::symlink;
        let dir = std::env::temp_dir().join(format!("ts_singleton_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let lock = dir.join("SingletonLock");
        let _ = std::fs::remove_file(&lock);

        symlink("some-other-host-4242", &lock).unwrap();
        remove_foreign_profile_lock(&dir);
        assert!(std::fs::read_link(&lock).is_err());

        let host = std::process::Command::new("hostname").output().unwrap();
        let host = String::from_utf8(host.stdout).unwrap();
        symlink(format!("{}-4242", host.trim()), &lock).unwrap();
        remove_foreign_profile_lock(&dir);
        assert!(std::fs::read_link(&lock).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
