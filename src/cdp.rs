use anyhow::{Context, Result, anyhow};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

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

#[cfg(target_os = "windows")]
mod job_object {
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::ptr::null_mut;

    type Handle = *mut c_void;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: u32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const PROCESS_SET_QUOTA: u32 = 0x0100;
    const PROCESS_TERMINATE: u32 = 0x0001;

    #[repr(C)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    struct BasicLimitInfo {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    struct ExtendedLimitInfo {
        basic_limit_information: BasicLimitInfo,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(lp_job_attributes: *mut c_void, lp_name: *const u16) -> Handle;
        fn SetInformationJobObject(
            h_job: Handle,
            job_object_information_class: u32,
            lp_job_object_information: *const c_void,
            cb_job_object_information_length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(h_job: Handle, h_process: Handle) -> i32;
        fn OpenProcess(dw_desired_access: u32, b_inherit_handle: i32, dw_process_id: u32)
        -> Handle;
        fn CloseHandle(h_object: Handle) -> i32;
    }

    /// Windows Job Object with `KILL_ON_JOB_CLOSE`: dropping this handle terminates Chrome
    /// and all of its child renderer/GPU/crashpad processes automatically.
    pub struct JobGuard(Handle);

    unsafe impl Send for JobGuard {}
    unsafe impl Sync for JobGuard {}

    impl JobGuard {
        pub fn attach(pid: u32) -> Option<Self> {
            unsafe {
                let job = CreateJobObjectW(null_mut(), null_mut());
                if job.is_null() {
                    return None;
                }
                let mut info: ExtendedLimitInfo = zeroed();
                info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    job,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                    (&info as *const ExtendedLimitInfo).cast(),
                    size_of::<ExtendedLimitInfo>() as u32,
                );
                if ok == 0 {
                    CloseHandle(job);
                    return None;
                }
                let proc = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
                if proc.is_null() {
                    CloseHandle(job);
                    return None;
                }
                let assigned = AssignProcessToJobObject(job, proc);
                CloseHandle(proc);
                if assigned == 0 {
                    CloseHandle(job);
                    return None;
                }
                Some(Self(job))
            }
        }
    }

    impl Drop for JobGuard {
        fn drop(&mut self) {
            unsafe {
                if !self.0.is_null() {
                    CloseHandle(self.0);
                    self.0 = null_mut();
                }
            }
        }
    }
}

#[cfg(unix)]
mod unix_pgroup {
    const SIGKILL: i32 = 9;

    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }

    /// Ensures Chrome and all its renderer/GPU/crashpad children in the child process group
    /// are terminated if the session is dropped or times out.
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

        pub fn disarm(&mut self) {
            self.0 = 0;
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
    pgroup: Option<unix_pgroup::ProcessGroupGuard>,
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
        std::fs::create_dir_all(&abs_profile)
            .with_context(|| format!("Failed to create profile dir {}", abs_profile.display()))?;

        #[cfg(unix)]
        remove_foreign_profile_lock(&abs_profile);

        let port = pick_free_port()?;
        let mut cmd = Command::new(&browser);
        cmd.arg(format!("--remote-debugging-port={port}"))
            .arg(format!("--user-data-dir={}", abs_profile.display()))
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
        if linux_needs_no_sandbox() {
            cmd.arg("--no-sandbox")
                .arg("--disable-dev-shm-usage")
                .arg("--password-store=basic");
        }

        #[cfg(unix)]
        cmd.process_group(0);

        let mut child = cmd
            .spawn()
            .with_context(|| format!("Failed to launch browser at {}", browser.display()))?;

        #[cfg(target_os = "windows")]
        let job = child.id().and_then(job_object::JobGuard::attach);
        #[cfg(unix)]
        let mut pgroup = child.id().and_then(unix_pgroup::ProcessGroupGuard::new);

        let ws_url = match wait_for_page_ws_url(port, &mut child).await {
            Ok(url) => url,
            Err(err) => {
                #[cfg(unix)]
                if let Some(pg) = pgroup.as_mut() {
                    if child.id().is_some() {
                        pg.kill_group();
                    } else {
                        pg.disarm();
                    }
                }
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Err(err);
            }
        };

        let conn = match CdpConn::connect(&ws_url).await {
            Ok(c) => c,
            Err(err) => {
                #[cfg(unix)]
                if let Some(pg) = pgroup.as_mut() {
                    if child.id().is_some() {
                        pg.kill_group();
                    } else {
                        pg.disarm();
                    }
                }
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Err(err);
            }
        };

        let mut session = Self {
            child,
            conn,
            #[cfg(target_os = "windows")]
            _job: job,
            #[cfg(unix)]
            pgroup,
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
        let found = res
            .get("cookies")
            .and_then(|c| c.as_array())
            .and_then(|arr| {
                arr.iter().find(|c| {
                    let is_session = c.get("name").and_then(|n| n.as_str()) == Some("sessionid");
                    let non_empty = c
                        .get("value")
                        .and_then(|v| v.as_str())
                        .map(|s| !s.is_empty())
                        .unwrap_or(false);
                    let not_expired = c
                        .get("expires")
                        .and_then(|e| e.as_f64())
                        .map(|exp| exp <= 0.0 || exp > now_secs)
                        .unwrap_or(true);
                    is_session && non_empty && not_expired
                })
            })
            .and_then(|c| c.get("value"))
            .and_then(|v| v.as_str())
            .map(str::to_string);
        Ok(found)
    }

    pub fn is_browser_exited(&mut self) -> bool {
        if matches!(self.child.try_wait(), Ok(Some(_))) {
            self.exited = true;
            #[cfg(unix)]
            if let Some(pg) = self.pgroup.as_mut() {
                pg.disarm();
            }
            return true;
        }
        false
    }

    /// Closes Chrome gracefully. Pass `wait_for_flush = true` after `login` so newly written
    /// cookies flush cleanly; regular runs still wait up to 700ms (returning immediately on exit)
    /// so rotated session cookies flush without forced kills.
    pub async fn close(mut self, wait_for_flush: bool) {
        if self.exited {
            return;
        }
        let (cdp_ms, wait_ms) = if wait_for_flush {
            (1500, 1800)
        } else {
            (300, 700)
        };
        let _ = timeout(
            Duration::from_millis(cdp_ms),
            self.conn.call("Browser.close", json!({})),
        )
        .await;
        let _ = timeout(Duration::from_millis(80), self.conn.close()).await;
        let waited = timeout(Duration::from_millis(wait_ms), self.child.wait()).await;
        if matches!(waited, Ok(Ok(_))) {
            #[cfg(unix)]
            if let Some(pg) = self.pgroup.as_mut() {
                pg.disarm();
            }
        } else {
            #[cfg(unix)]
            if let Some(pg) = self.pgroup.as_mut() {
                pg.kill_group();
            }
            let _ = self.child.kill().await;
            let _ = timeout(Duration::from_millis(500), self.child.wait()).await;
        }
        self.exited = true;
    }
}

impl Drop for BrowserSession {
    fn drop(&mut self) {
        if !self.exited {
            #[cfg(unix)]
            if let Some(pg) = self.pgroup.as_mut() {
                pg.kill_group();
            }
            let _ = self.child.start_kill();
        }
        // On Windows, dropping `_job` closes the Job Object handle and terminates lingering children;
        // on Unix, dropping `pgroup` sends SIGKILL to the browser process group if not disarmed.
    }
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

fn pick_free_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").context("Failed to bind ephemeral port")?;
    Ok(listener.local_addr()?.port())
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

async fn wait_for_page_ws_url(port: u16, child: &mut Child) -> Result<String> {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(anyhow!(
                "Browser exited immediately with status {status}. Close any existing browser using the same .profile directory."
            ));
        }

        if let Ok(targets) = fetch_local_json_list(port).await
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
        sleep(Duration::from_millis(10)).await;
    }

    Err(anyhow!(
        "Timed out waiting for Chrome DevTools endpoint on port {port}"
    ))
}

pub fn find_browser(override_path: Option<&str>) -> Result<PathBuf> {
    if let Some(p) = override_path {
        let path = PathBuf::from(p);
        if path.is_file() {
            return Ok(path);
        }
        return Err(anyhow!("Configured browser_path is not a file: {p}"));
    }

    for env_key in ["TIKTOK_STREAK_BROWSER", "CHROME_BIN", "CHROMIUM_BIN"] {
        if let Ok(val) = std::env::var(env_key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                let path = PathBuf::from(trimmed);
                if path.is_file() {
                    return Ok(path);
                }
            }
        }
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
                    break;
                }
            }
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
