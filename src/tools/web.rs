//! Web access: `web_search` (search) and `web_fetch` (fetch a URL and extract
//! readable text).
//!
//! `web_search` tries a configurable, ordered list of backends
//! (`THEGAN_SEARCH_BACKENDS`, default `tavily,google,searxng,duckduckgo,wikipedia`)
//! and returns the first non-empty result set:
//!   1. **Tavily** — a real web search; needs `TAVILY_API_KEY`.
//!   2. **Google Programmable Search** — the Custom Search JSON API; needs
//!      `GOOGLE_SEARCH_API_KEY` and `GOOGLE_SEARCH_CX`.
//!   3. **SearxNG** — a self-hosted instance via `THEGAN_SEARCH_URL`.
//!   4. **DuckDuckGo Instant Answer API** — keyless, but only "instant answers".
//!   5. **Wikipedia** — keyless; factual.
//!
//! A backend that is not configured (no key / no URL) is skipped.
//!
//! Public search engines (DuckDuckGo HTML, Mojeek, Brave, Ecosia, Startpage …)
//! and the public SearxNG instances now all sit behind JavaScript/bot walls, so
//! scraping them from a server is not viable — hence Tavily or a self-hosted
//! SearxNG for real search, and the two keyless APIs as a fallback. `web_fetch`
//! works on any public URL and needs no backend.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use reqwest::Url;
use serde_json::Value;

use super::arg;

const UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120 Safari/537.36";
/// A self-identifying agent for the search APIs. Some sites — Wikipedia's
/// Varnish, for one — reject a *browser* UA on HTTP/1.1 (the only version
/// reqwest speaks without the `http2` feature) as an obvious bot, while a
/// descriptive UA is served normally.
const API_UA: &str = "thegan/0.3 (https://thegan.klauslochmann.com)";

/// Default cap on the text returned by `web_fetch` (chars), overridable per call
/// with `max_chars` or globally with `THEGAN_WEB_MAX_CHARS`.
const DEFAULT_MAX_CHARS: usize = 20_000;
/// Hard cap on the raw response body we download.
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

/// One search hit.
struct Hit {
    title: String,
    url: String,
    snippet: String,
}

fn timeout_secs() -> u64 {
    std::env::var("THEGAN_WEB_TIMEOUT")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&s| s > 0)
        .unwrap_or(20)
}

fn client(ua: &str) -> Result<reqwest::Client, String> {
    builder(ua)
        .build()
        .map_err(|e| format!("build http client: {e}"))
}

/// The client settings every web call shares. A fresh client per call is
/// deliberate: each web call runs on its own short-lived runtime (see
/// `run_http`), and a cached client would keep pooled connections and timers
/// registered with the *first* call's runtime — reusing it from a later runtime
/// hangs forever.
fn builder(ua: &str) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .user_agent(ua)
        .timeout(Duration::from_secs(timeout_secs()))
        .connect_timeout(Duration::from_secs(10))
}

/// Render a `reqwest` failure with the request URL scrubbed.
///
/// `reqwest::Error`'s `Display` appends the URL the request was made for, and
/// Google's Custom Search URL carries `GOOGLE_SEARCH_API_KEY` and the engine id
/// in its query string. That text reaches the journal and the tool result the
/// model sees, so the URL is replaced — the same treatment Telegram errors get.
fn key_err(e: &reqwest::Error, url: &str) -> String {
    e.to_string().replace(url, "<google>")
}

/// Run a future to completion on its own thread with a fresh runtime.
///
/// The agent's tool loop is synchronous (`block_in_place`), and a runtime can
/// neither be created nor driven from inside an existing runtime context — so
/// the HTTP work gets a small dedicated thread and runtime of its own. Shared
/// with the MCP client, which cannot build `reqwest` types in a runtime either.
pub(crate) fn run_http<F, Fut, T>(f: F) -> T
where
    F: FnOnce() -> Fut + Send,
    Fut: std::future::Future<Output = T>,
    T: Send,
{
    std::thread::scope(|s| {
        s.spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build web runtime")
                .block_on(f())
        })
        .join()
        .expect("web worker thread panicked")
    })
}

// ---------------------------------------------------------------------------
// web_search
// ---------------------------------------------------------------------------

pub fn search(args: &Value) -> String {
    let Some(query) = arg(args, "query") else {
        return "error: missing 'query'".into();
    };
    let query = query.trim();
    if query.is_empty() {
        return "error: 'query' must not be empty".into();
    }
    let count = args
        .get("count")
        .and_then(Value::as_u64)
        .unwrap_or(8)
        .clamp(1, 20) as usize;
    match run_http(|| run_search(query, count)) {
        Ok(s) => s,
        Err(e) => format!("error: {e}"),
    }
}

/// Search backends, tried in the order set by `THEGAN_SEARCH_BACKENDS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Backend {
    Tavily,
    Google,
    Searxng,
    DuckDuckGo,
    Wikipedia,
}

impl Backend {
    fn parse(s: &str) -> Option<Backend> {
        match s.trim().to_ascii_lowercase().as_str() {
            "tavily" => Some(Backend::Tavily),
            "google" | "gsearch" | "google-cse" | "cse" => Some(Backend::Google),
            "searxng" | "searx" => Some(Backend::Searxng),
            "duckduckgo" | "ddg" => Some(Backend::DuckDuckGo),
            "wikipedia" | "wiki" => Some(Backend::Wikipedia),
            _ => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Backend::Tavily => "Tavily",
            Backend::Google => "Google",
            Backend::Searxng => "SearxNG",
            Backend::DuckDuckGo => "DuckDuckGo Instant Answer",
            Backend::Wikipedia => "Wikipedia",
        }
    }

    /// Whether this backend has everything it needs to run right now.
    fn configured(self) -> bool {
        match self {
            Backend::Tavily => tavily_key().is_some(),
            Backend::Google => google_key().is_some() && google_cx().is_some(),
            Backend::Searxng => search_url().is_some(),
            Backend::DuckDuckGo | Backend::Wikipedia => true,
        }
    }
}

/// Default order: Tavily (when a key is set), Google Programmable Search, then a
/// self-hosted SearxNG, then the two keyless APIs.
const DEFAULT_BACKENDS: &str = "tavily,google,searxng,duckduckgo,wikipedia";

/// Parse `THEGAN_SEARCH_BACKENDS` into an ordered, de-duplicated backend list.
/// Unknown names are logged and skipped; an empty result falls back to the
/// default order.
fn backend_order() -> Vec<Backend> {
    let raw =
        std::env::var("THEGAN_SEARCH_BACKENDS").unwrap_or_else(|_| DEFAULT_BACKENDS.to_string());
    let mut out = Vec::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        match Backend::parse(part) {
            Some(b) if !out.contains(&b) => out.push(b),
            Some(_) => {}
            None => {
                crate::error!("unknown search backend {part:?} in THEGAN_SEARCH_BACKENDS; ignoring")
            }
        }
    }
    if out.is_empty() {
        out = DEFAULT_BACKENDS
            .split(',')
            .filter_map(Backend::parse)
            .collect();
    }
    out
}

fn tavily_key() -> Option<String> {
    std::env::var("TAVILY_API_KEY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn search_url() -> Option<String> {
    std::env::var("THEGAN_SEARCH_URL")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
}

/// Google Programmable Search (Custom Search JSON API). The key is deliberately
/// *not* `GOOGLE_API_KEY`: that name belongs to the Google *LLM* provider, and
/// the two are different credentials.
fn google_key() -> Option<String> {
    std::env::var("GOOGLE_SEARCH_API_KEY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn google_cx() -> Option<String> {
    std::env::var("GOOGLE_SEARCH_CX")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

async fn run_search(query: &str, count: usize) -> Result<String, String> {
    let client = client(API_UA)?;
    let mut tried: Vec<&str> = Vec::new();
    let mut failed: Vec<String> = Vec::new();

    for backend in backend_order() {
        if !backend.configured() {
            continue;
        }
        let result = match backend {
            Backend::Tavily => tavily(&client, query, count).await,
            Backend::Google => google(&client, query, count).await,
            Backend::Searxng => {
                let base = search_url().unwrap_or_default();
                searxng(&client, &base, query, count).await
            }
            Backend::DuckDuckGo => ddg_instant(&client, query).await,
            Backend::Wikipedia => wikipedia(&client, query, count).await,
        };
        match result {
            Ok(mut hits) if !hits.is_empty() => {
                hits.truncate(count);
                return Ok(format_hits(backend.label(), &hits));
            }
            Ok(_) => tried.push(backend.label()),
            Err(e) => {
                crate::debug!("{} failed: {e}", backend.label());
                failed.push(format!("{} ({e})", backend.label()));
            }
        }
    }

    let mut out = format!("no results for {query:?}.");
    if !tried.is_empty() {
        out.push_str(&format!(" Tried: {}.", tried.join(", ")));
    }
    if !failed.is_empty() {
        out.push_str(&format!(" Failed: {}.", failed.join("; ")));
    }
    if tavily_key().is_none() && search_url().is_none() && google_key().is_none() {
        out.push_str(" Set TAVILY_API_KEY, GOOGLE_SEARCH_API_KEY or THEGAN_SEARCH_URL for a stronger search.");
    }
    Ok(out)
}

// --- Tavily ----------------------------------------------------------------

async fn tavily(client: &reqwest::Client, query: &str, count: usize) -> Result<Vec<Hit>, String> {
    let key = tavily_key().ok_or("TAVILY_API_KEY is not set")?;
    let url = std::env::var("THEGAN_TAVILY_URL")
        .unwrap_or_else(|_| "https://api.tavily.com/search".to_string());
    let body = serde_json::json!({
        "api_key": key,
        "query": query,
        "max_results": count,
        "search_depth": "basic",
        "include_answer": false,
        "include_raw_content": false,
    });
    let resp = client
        .post(&url)
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {key}"))
        .json(&body)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = resp.status();
    let text = resp.text().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!(
            "tavily HTTP {status}: {}",
            text.chars().take(200).collect::<String>()
        ));
    }
    parse_tavily(&text, count)
}

fn parse_tavily(text: &str, count: usize) -> Result<Vec<Hit>, String> {
    let v: Value = serde_json::from_str(text).map_err(|e| format!("tavily: invalid JSON: {e}"))?;
    let mut out = Vec::new();
    if let Some(arr) = v.get("results").and_then(Value::as_array) {
        for r in arr.iter().take(count) {
            out.push(Hit {
                title: str_of(r, "title"),
                url: str_of(r, "url"),
                snippet: str_of(r, "content"),
            });
        }
    }
    Ok(out)
}

// --- Google Programmable Search (Custom Search JSON API) ----------------------

async fn google(client: &reqwest::Client, query: &str, count: usize) -> Result<Vec<Hit>, String> {
    let key = google_key().ok_or("GOOGLE_SEARCH_API_KEY is not set")?;
    let cx = google_cx().ok_or("GOOGLE_SEARCH_CX is not set")?;
    let base = std::env::var("THEGAN_GOOGLE_SEARCH_URL")
        .unwrap_or_else(|_| "https://www.googleapis.com/customsearch/v1".to_string());
    // The JSON API returns at most 10 results per request.
    let num = count.clamp(1, 10);
    let url = format!(
        "{base}?key={}&cx={}&q={}&num={num}",
        enc(&key),
        enc(&cx),
        enc(query)
    );
    let resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| key_err(&e, &url))?;
    let status = resp.status();
    let text = resp.text().await.map_err(|e| key_err(&e, &url))?;
    if !status.is_success() {
        return Err(format!(
            "google HTTP {status}: {}",
            text.chars().take(200).collect::<String>()
        ));
    }
    parse_google(&text, count)
}

fn parse_google(text: &str, count: usize) -> Result<Vec<Hit>, String> {
    let v: Value = serde_json::from_str(text).map_err(|e| format!("google: invalid JSON: {e}"))?;
    let mut out = Vec::new();
    if let Some(arr) = v.get("items").and_then(Value::as_array) {
        for r in arr.iter().take(count) {
            out.push(Hit {
                title: str_of(r, "title"),
                url: str_of(r, "link"),
                snippet: str_of(r, "snippet"),
            });
        }
    }
    Ok(out)
}

fn format_hits(source: &str, hits: &[Hit]) -> String {
    let mut out = format!("Results (source: {source}):\n");
    for (i, h) in hits.iter().enumerate() {
        let title = if h.title.trim().is_empty() {
            "(untitled)"
        } else {
            h.title.trim()
        };
        out.push_str(&format!(
            "{}. {}\n   {}\n   {}\n",
            i + 1,
            title,
            h.url.trim(),
            h.snippet.split_whitespace().collect::<Vec<_>>().join(" ")
        ));
    }
    out.trim_end().to_string()
}

// --- SearxNG (JSON API) ----------------------------------------------------

async fn searxng(
    client: &reqwest::Client,
    base: &str,
    query: &str,
    count: usize,
) -> Result<Vec<Hit>, String> {
    let url = format!("{base}/search?q={}&format=json&safesearch=0", enc(query));
    let resp = client.get(&url).send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("searxng HTTP {}", resp.status()));
    }
    let text = resp.text().await.map_err(|e| e.to_string())?;
    parse_searx(&text, count)
}

fn parse_searx(text: &str, count: usize) -> Result<Vec<Hit>, String> {
    let v: Value = serde_json::from_str(text).map_err(|e| format!("searxng: invalid JSON: {e}"))?;
    let mut out = Vec::new();
    if let Some(arr) = v.get("results").and_then(Value::as_array) {
        for r in arr.iter().take(count) {
            out.push(Hit {
                title: str_of(r, "title"),
                url: str_of(r, "url"),
                snippet: str_of(r, "content"),
            });
        }
    }
    Ok(out)
}

// --- DuckDuckGo Instant Answer API -----------------------------------------

async fn ddg_instant(client: &reqwest::Client, query: &str) -> Result<Vec<Hit>, String> {
    let url = format!(
        "https://api.duckduckgo.com/?q={}&format=json&no_html=1&skip_disambig=1&t=thegan",
        enc(query)
    );
    let resp = client.get(&url).send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("duckduckgo HTTP {}", resp.status()));
    }
    let text = resp.text().await.map_err(|e| e.to_string())?;
    parse_ddg(&text)
}

fn parse_ddg(text: &str) -> Result<Vec<Hit>, String> {
    let v: Value =
        serde_json::from_str(text).map_err(|e| format!("duckduckgo: invalid JSON: {e}"))?;
    let mut out = Vec::new();
    let abstract_text = str_of(&v, "AbstractText");
    if !abstract_text.is_empty() {
        out.push(Hit {
            title: str_of(&v, "Heading"),
            url: str_of(&v, "AbstractURL"),
            snippet: abstract_text,
        });
    }
    if let Some(topics) = v.get("RelatedTopics").and_then(Value::as_array) {
        for t in topics {
            push_topic(t, &mut out);
        }
    }
    Ok(out)
}

fn push_topic(t: &Value, out: &mut Vec<Hit>) {
    if let Some(sub) = t.get("Topics").and_then(Value::as_array) {
        for s in sub {
            push_topic(s, out);
        }
        return;
    }
    let text = str_of(t, "Text");
    let url = str_of(t, "FirstURL");
    if !text.is_empty() && !url.is_empty() {
        let title = text.split(" - ").next().unwrap_or(&text).to_string();
        out.push(Hit {
            title,
            url,
            snippet: text,
        });
    }
}

// --- Wikipedia -------------------------------------------------------------

async fn wikipedia(
    client: &reqwest::Client,
    query: &str,
    count: usize,
) -> Result<Vec<Hit>, String> {
    let url = format!(
        "https://en.wikipedia.org/w/api.php?action=query&list=search&format=json&srlimit={count}\
         &srprop=snippet&srsearch={}",
        enc(query)
    );
    let resp = client.get(&url).send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("wikipedia HTTP {}", resp.status()));
    }
    let text = resp.text().await.map_err(|e| e.to_string())?;
    parse_wikipedia(&text, count)
}

fn parse_wikipedia(text: &str, count: usize) -> Result<Vec<Hit>, String> {
    let v: Value =
        serde_json::from_str(text).map_err(|e| format!("wikipedia: invalid JSON: {e}"))?;
    let mut out = Vec::new();
    if let Some(arr) = v.pointer("/query/search").and_then(Value::as_array) {
        for r in arr.iter().take(count) {
            let title = str_of(r, "title");
            out.push(Hit {
                url: format!(
                    "https://en.wikipedia.org/wiki/{}",
                    enc(&title.replace(' ', "_"))
                ),
                title,
                snippet: collapse_ws(&decode_entities(&strip_tags(&str_of(r, "snippet")))),
            });
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// web_fetch
// ---------------------------------------------------------------------------

pub fn fetch(args: &Value) -> String {
    let Some(url) = arg(args, "url") else {
        return "error: missing 'url'".into();
    };
    let url = url.trim();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return "error: 'url' must start with http:// or https://".into();
    }
    let max_chars = args
        .get("max_chars")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .or_else(|| {
            std::env::var("THEGAN_WEB_MAX_CHARS")
                .ok()
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(DEFAULT_MAX_CHARS)
        .clamp(500, 400_000);

    match run_http(|| fetch_url(url)) {
        Ok((ctype, body)) => {
            let text = if ctype.contains("html") {
                let mut t = String::new();
                if let Some(title) = html_title(&body) {
                    t.push_str(&format!("# {title}\n\n"));
                }
                t.push_str(&html_to_text(&body));
                t
            } else {
                body
            };
            let text = text.trim();
            if text.is_empty() {
                return format!("(no readable text at {url})");
            }
            truncate(text, max_chars)
        }
        Err(e) => format!("error: {e}"),
    }
}

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let cut: String = text.chars().take(max_chars).collect();
    format!("{cut}\n…\n[truncated at {max_chars} characters]")
}

/// Redirects `web_fetch` follows by hand. Every hop is checked before anything
/// is connected to, so a page cannot bounce the agent into the LAN or onto the
/// machine itself. The count matches what reqwest used to follow.
const FETCH_MAX_HOPS: usize = 10;

/// The `Accept` header sent with every hop.
const FETCH_ACCEPT: &str =
    "text/html,text/plain,application/xhtml+xml,application/json;q=0.9,*/*;q=0.5";

async fn fetch_url(url: &str) -> Result<(String, String), String> {
    fetch_with(url, |u| Box::pin(check_hop(u))).await
}

/// The future a hop check returns, boxed so that `fetch_with` can take the
/// check as a closure: the tests substitute their own, because a mock server
/// has to live on loopback, which the real check refuses.
type HopFuture = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<(String, SocketAddr), String>> + Send>,
>;

/// Fetch `url`, following redirects one hop at a time. Each hop goes through
/// `check`, which names the host and the address to connect to.
async fn fetch_with<F>(url: &str, check: F) -> Result<(String, String), String>
where
    F: Fn(Url) -> HopFuture,
{
    let mut target = url.to_string();
    let mut hops = 0usize;
    loop {
        let parsed = Url::parse(&target).map_err(|e| format!("bad url {target}: {e}"))?;
        let (host, addr) = check(parsed.clone()).await?;
        let resp = hop_client(&host, addr)?
            .get(parsed.clone())
            .header(reqwest::header::ACCEPT, FETCH_ACCEPT)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = resp.status();
        if let Some(next) = redirect_target(&resp, &parsed)? {
            hops += 1;
            if hops > FETCH_MAX_HOPS {
                return Err(format!("more than {FETCH_MAX_HOPS} redirects"));
            }
            target = next;
            continue;
        }
        if !status.is_success() {
            return Err(format!("HTTP {status} for {target}"));
        }
        return read_body(resp).await;
    }
}

/// The client for one hop: it follows no redirects on its own (the loop above
/// does that, checking each target) and the hostname is pinned to the address
/// that was checked, so a second lookup cannot answer differently.
fn hop_client(host: &str, addr: SocketAddr) -> Result<reqwest::Client, String> {
    builder(UA)
        .redirect(reqwest::redirect::Policy::none())
        .resolve_to_addrs(host, &[addr])
        .build()
        .map_err(|e| format!("build http client: {e}"))
}

/// Where a `301/302/303/307/308` points, if this response is one.
fn redirect_target(resp: &reqwest::Response, base: &Url) -> Result<Option<String>, String> {
    let status = resp.status();
    if !matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
        return Ok(None);
    }
    let location = resp
        .headers()
        .get(reqwest::header::LOCATION)
        .ok_or_else(|| format!("HTTP {status} without a Location header"))?
        .to_str()
        .map_err(|_| format!("HTTP {status}: Location is not text"))?;
    let next = base
        .join(location)
        .map_err(|e| format!("HTTP {status}: bad Location {location}: {e}"))?;
    Ok(Some(next.to_string()))
}

/// Check one hop of a fetch and resolve it.
///
/// A name that resolves to anything but public addresses is refused as a whole,
/// and the caller pins it to the returned address.
async fn check_hop(url: Url) -> Result<(String, SocketAddr), String> {
    let scheme = url.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(format!("{url}: scheme {scheme} is not allowed"));
    }
    let host = url
        .host_str()
        .ok_or_else(|| format!("{url}: no host"))?
        .to_string();
    let port = url
        .port_or_known_default()
        .ok_or_else(|| format!("{url}: no port"))?;
    // `host_str` keeps the brackets of an IPv6 literal.
    let name = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let addrs: Vec<SocketAddr> = match name.parse::<IpAddr>() {
        // An IP literal needs no lookup.
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => tokio::net::lookup_host((name.as_str(), port))
            .await
            .map_err(|e| format!("cannot resolve {name}: {e}"))?
            .collect(),
    };
    if let Some(bad) = addrs.iter().find(|a| !is_public_ip(a.ip())) {
        return Err(format!(
            "refusing {url}: {} is not a public address",
            bad.ip()
        ));
    }
    let addr = *addrs
        .first()
        .ok_or_else(|| format!("cannot resolve {name}: no addresses"))?;
    Ok((name, addr))
}

/// Whether `web_fetch` may connect to this address. Only globally routable
/// addresses are allowed: the machine itself (loopback), the LAN (private
/// ranges), link-local — 169.254.169.254, the cloud metadata service — and the
/// other reserved blocks are all refused. A fetched page can carry an
/// instruction to fetch a second URL, so `web_fetch` must not become a way into
/// the network the agent runs in.
fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || a == 0
                || (a == 100 && (64..=127).contains(&b)) // carrier-grade NAT
                || (a == 192 && b == 0) // 192.0.0.0/24, 192.0.2.0/24
                || (a == 198 && (b == 18 || b == 19 || b == 51)) // 198.18/15, 198.51.100/24
                || (a == 203 && b == 0) // 203.0.113.0/24
                || a >= 240) // 240.0.0.0/4, including the broadcast address
        }
        IpAddr::V6(v6) => {
            // An IPv4-mapped address is an IPv4 address in disguise.
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(v4));
            }
            let [s0, s1, ..] = v6.segments();
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s0 & 0xfe00) == 0xfc00 // fc00::/7 unique local
                || (s0 & 0xffc0) == 0xfe80 // fe80::/10 link local
                || (s0 == 0x2001 && s1 == 0x0db8)) // 2001:db8::/32 documentation
        }
    }
}

/// Read the body of a response, capped at [`MAX_BODY_BYTES`].
async fn read_body(mut resp: reqwest::Response) -> Result<(String, String), String> {
    let ctype = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        if buf.len() + chunk.len() > MAX_BODY_BYTES {
            let take = MAX_BODY_BYTES - buf.len();
            buf.extend_from_slice(&chunk[..take]);
            break;
        }
        buf.extend_from_slice(&chunk);
    }
    Ok((ctype, String::from_utf8_lossy(&buf).into_owned()))
}

// ---------------------------------------------------------------------------
// HTML → text
// ---------------------------------------------------------------------------

/// Strip tags, decode entities and collapse whitespace. Not a full parser, but
/// good enough to hand a page to a language model.
fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 3);
    let n = html.len();
    let mut i = 0usize;
    while i < n {
        if html.as_bytes()[i] != b'<' {
            let start = i;
            while i < n && html.as_bytes()[i] != b'<' {
                i += 1;
            }
            out.push_str(&html[start..i]);
            continue;
        }
        let rest = &html[i..];
        if starts_with_ignore_case(rest, "<script") {
            i = skip_block(html, i, "</script>");
            continue;
        }
        if starts_with_ignore_case(rest, "<style") {
            i = skip_block(html, i, "</style>");
            continue;
        }
        if starts_with_ignore_case(rest, "<noscript") {
            i = skip_block(html, i, "</noscript>");
            continue;
        }
        if rest.starts_with("<!--") {
            match rest.find("-->") {
                Some(p) => {
                    i += p + 3;
                    continue;
                }
                None => break,
            }
        }
        let tagname: String = rest[1..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '/')
            .collect();
        if is_block_tag(tagname.trim_matches('/')) {
            out.push('\n');
        }
        match rest.find('>') {
            Some(p) => i += p + 1,
            None => break,
        }
    }
    collapse_ws(&decode_entities(&out))
}

/// ASCII-case-insensitive prefix test on bytes: no allocation, and no char
/// boundary to get wrong.
fn starts_with_ignore_case(s: &str, prefix: &str) -> bool {
    s.as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
}

fn skip_block(html: &str, start: usize, end: &str) -> usize {
    match html[start..].find(end) {
        Some(p) => start + p + end.len(),
        None => html.len(),
    }
}

fn is_block_tag(tag: &str) -> bool {
    matches!(
        tag,
        "p" | "br"
            | "div"
            | "li"
            | "ul"
            | "ol"
            | "tr"
            | "table"
            | "section"
            | "article"
            | "header"
            | "footer"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "blockquote"
            | "pre"
            | "hr"
            | "form"
            | "nav"
            | "aside"
            | "main"
            | "figure"
            | "figcaption"
            | "dl"
            | "dt"
            | "dd"
    )
}

fn html_title(html: &str) -> Option<String> {
    let low = html.to_ascii_lowercase();
    let start = low.find("<title")?;
    let gt = low[start..].find('>')? + start + 1;
    let end = low[gt..].find("</title>")? + gt;
    let title = collapse_ws(&decode_entities(&html[gt..end]));
    if title.is_empty() {
        None
    } else {
        Some(title)
    }
}

/// Remove everything between `<` and `>` (used for Wikipedia snippets).
fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out
}

fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut blank = 0u32;
    for line in s.split('\n') {
        let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.is_empty() {
            blank += 1;
            if blank <= 1 {
                out.push('\n');
            }
        } else {
            blank = 0;
            out.push_str(&line);
            out.push('\n');
        }
    }
    out.trim().to_string()
}

fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos..];
        // An entity is short; look for its terminator within a small window.
        let semi = after
            .char_indices()
            .take_while(|(k, _)| *k <= 10)
            .find(|(_, c)| *c == ';')
            .map(|(k, _)| k);
        match semi.and_then(|k| decode_entity(&after[..=k])) {
            Some(c) => {
                out.push(c);
                rest = &after[semi.unwrap() + 1..];
            }
            None => {
                out.push('&');
                rest = &after[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Decode one `&name;` / `&#nn;` / `&#xhh;` entity.
fn decode_entity(s: &str) -> Option<char> {
    let inner = s.strip_prefix('&')?.strip_suffix(';')?;
    if inner.is_empty() || inner.len() > 8 {
        return None;
    }
    if let Some(hex) = inner
        .strip_prefix("#x")
        .or_else(|| inner.strip_prefix("#X"))
    {
        return u32::from_str_radix(hex, 16).ok().and_then(char::from_u32);
    }
    if let Some(dec) = inner.strip_prefix('#') {
        return dec.parse::<u32>().ok().and_then(char::from_u32);
    }
    Some(match inner {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        "hellip" => '…',
        "mdash" => '—',
        "ndash" => '–',
        "rsquo" => '’',
        "lsquo" => '‘',
        "ldquo" => '“',
        "rdquo" => '”',
        "copy" => '©',
        "reg" => '®',
        "trade" => '™',
        "deg" => '°',
        "euro" => '€',
        "pound" => '£',
        "laquo" => '«',
        "raquo" => '»',
        "middot" => '·',
        "bull" => '•',
        "times" => '×',
        "divide" => '÷',
        "sect" => '§',
        "para" => '¶',
        "minus" => '−',
        "ge" => '≥',
        "le" => '≤',
        "rarr" => '→',
        "larr" => '←',
        "harr" => '↔',
        _ => return None,
    })
}

/// Percent-encode every byte outside the RFC 3986 unreserved set (query values,
/// path segments).
fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn str_of(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    /// A multibyte character across byte 9 after a `<` used to lowercase the
    /// whole rest of the page for that tag: quadratic, minutes for a few MB.
    #[test]
    fn non_ascii_pages_convert_in_linear_time() {
        let page = "<br>日本語テキスト".repeat(40_000);
        let started = std::time::Instant::now();
        let text = super::html_to_text(&page);
        assert!(text.starts_with("日本語テキスト"));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn script_and_style_are_skipped_in_any_case() {
        let page = "a<SCRIPT>x</script>b<Style>y</style>c<noScript>z</noscript>d";
        assert_eq!(super::html_to_text(page), "abcd");
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn extracts_text_and_title() {
        let html = "<html><head><title>A &amp; B</title><style>x{y:1}</style>\
                    <script>var x=1;</script></head><body><h1>Hello</h1>\
                    <p>World&nbsp;&mdash; ok</p><!-- c --><ul><li>one</li><li>two</li></ul>\
                    </body></html>";
        assert_eq!(html_title(html).as_deref(), Some("A & B"));
        let text = html_to_text(html);
        assert!(text.contains("Hello"));
        assert!(text.contains("World — ok"), "{text}");
        assert!(text.contains("one"));
        assert!(!text.contains("var x"));
        assert!(!text.contains("x{y"));
        assert!(!text.contains("<!--"));
    }

    #[test]
    fn decodes_entities() {
        assert_eq!(
            decode_entities("a &amp; b &#65; &#x42; &lt;"),
            "a & b A B <"
        );
        assert_eq!(decode_entities("plain & unknown ;"), "plain & unknown ;");
        assert_eq!(decode_entities("100% &euro; 5 &times; 3"), "100% € 5 × 3");
    }

    #[test]
    fn encodes_query() {
        assert_eq!(enc("a b&c=d/e"), "a%20b%26c%3Dd%2Fe");
        assert_eq!(enc("caf\u{e9}"), "caf%C3%A9");
    }

    #[test]
    fn parses_wikipedia() {
        let body = r#"{"query":{"search":[
            {"title":"OpenWrt","snippet":"an <span class=\"searchmatch\">open</span>-source project"}
        ]}}"#;
        let hits = parse_wikipedia(body, 5).expect("valid JSON");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "OpenWrt");
        assert_eq!(hits[0].url, "https://en.wikipedia.org/wiki/OpenWrt");
        assert_eq!(hits[0].snippet, "an open-source project");
    }

    #[test]
    fn parses_ddg() {
        let body = r#"{"Heading":"OpenWrt","AbstractText":"an OS","AbstractURL":"https://ex/1",
            "RelatedTopics":[{"Text":"OpenWrt - wiki","FirstURL":"https://ex/2"},
            {"Name":"x","Topics":[{"Text":"nested","FirstURL":"https://ex/3"}]}]}"#;
        let hits = parse_ddg(body).expect("valid JSON");
        let urls: Vec<&str> = hits.iter().map(|h| h.url.as_str()).collect();
        assert_eq!(urls, ["https://ex/1", "https://ex/2", "https://ex/3"]);
        assert_eq!(hits[1].title, "OpenWrt");
    }

    #[test]
    fn parses_searx() {
        let body = r#"{"results":[{"title":"T","url":"https://u","content":"c"}]}"#;
        let hits = parse_searx(body, 5).expect("valid JSON");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].url, "https://u");
    }

    #[test]
    fn parses_tavily() {
        let body = r#"{"query":"q","results":[
            {"title":"A","url":"https://a","content":"snippet a","score":0.9},
            {"title":"B","url":"https://b","content":"snippet b"}]}"#;
        let hits = parse_tavily(body, 5).expect("valid JSON");
        let urls: Vec<&str> = hits.iter().map(|h| h.url.as_str()).collect();
        assert_eq!(urls, ["https://a", "https://b"]);
        assert_eq!(hits[0].title, "A");
        assert_eq!(hits[1].snippet, "snippet b");
    }

    #[test]
    fn parses_google() {
        let body = r#"{"items":[
            {"title":"A","link":"https://a","snippet":"snippet a"},
            {"title":"B","link":"https://b","snippet":"snippet b"}],
            "searchInformation":{"totalResults":"2"}}"#;
        let hits = parse_google(body, 5).expect("valid JSON");
        let urls: Vec<&str> = hits.iter().map(|h| h.url.as_str()).collect();
        assert_eq!(urls, ["https://a", "https://b"]);
        assert_eq!(hits[0].title, "A");
        assert_eq!(hits[1].snippet, "snippet b");
        // An error payload (no `items`) yields no hits rather than panicking.
        assert!(parse_google(r#"{"error":{"code":403}}"#, 5)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn parses_backend_names() {
        assert_eq!(Backend::parse("Tavily"), Some(Backend::Tavily));
        assert_eq!(Backend::parse("google"), Some(Backend::Google));
        assert_eq!(Backend::parse(" ddg "), Some(Backend::DuckDuckGo));
        assert_eq!(Backend::parse("searx"), Some(Backend::Searxng));
        assert_eq!(Backend::parse("bogus"), None);
    }

    #[test]
    fn rejects_bad_url() {
        assert!(fetch(&json!({"url": "file:///etc/passwd"})).contains("http"));
        assert!(search(&json!({"query": "  "})).contains("must not be empty"));
    }

    // Live checks — run explicitly with `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn live_fetch_example() {
        let out = fetch(&json!({"url": "https://example.com"}));
        assert!(out.contains("Example Domain"), "{out}");
    }

    /// The mock/live search tests mutate process-wide env (backend order, keys,
    /// URLs); serialize them so parallel test threads cannot race each other's
    /// configuration — a raced mock server never gets its connection and the
    /// test hangs on `join`.
    static SEARCH_ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    #[ignore]
    fn live_search_wikipedia() {
        let _guard = SEARCH_ENV.lock().unwrap_or_else(|e| e.into_inner());
        let out = search(&json!({"query": "openwrt", "count": 3}));
        assert!(out.contains("wikipedia.org"), "{out}");
    }

    // Self-contained: a local mock server checks the Tavily request shape and
    // response parsing without touching the network. Run with
    // `cargo test -- --ignored mock_tavily`.
    #[test]
    #[ignore]
    fn mock_tavily_roundtrip() {
        let _guard = SEARCH_ENV.lock().unwrap_or_else(|e| e.into_inner());
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(req.starts_with("POST /search "), "bad request line: {req}");
            assert!(
                req.to_ascii_lowercase()
                    .contains("authorization: bearer tvly-test"),
                "missing auth header: {req}"
            );
            assert!(
                req.contains("\"api_key\":\"tvly-test\""),
                "missing api_key: {req}"
            );
            let body =
                r#"{"results":[{"title":"Mock","url":"https://mock.example/x","content":"hi"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).unwrap();
        });

        std::env::set_var("THEGAN_TAVILY_URL", format!("http://{addr}/search"));
        std::env::set_var("TAVILY_API_KEY", "tvly-test");
        std::env::set_var("THEGAN_SEARCH_BACKENDS", "tavily");
        let out = search(&json!({"query": "mock", "count": 2}));
        std::env::remove_var("THEGAN_TAVILY_URL");
        std::env::remove_var("TAVILY_API_KEY");
        std::env::remove_var("THEGAN_SEARCH_BACKENDS");
        server.join().unwrap();
        assert!(out.contains("https://mock.example/x"), "{out}");
        assert!(out.contains("Tavily"), "{out}");
    }

    // Self-contained: a local mock server checks the Google request shape and
    // response parsing without touching the network. Run with
    // `cargo test -- --ignored mock_google`.
    #[test]
    #[ignore]
    fn mock_google_roundtrip() {
        let _guard = SEARCH_ENV.lock().unwrap_or_else(|e| e.into_inner());
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(req.starts_with("GET /v1?"), "bad request line: {req}");
            assert!(req.contains("key=test-key"), "missing key: {req}");
            assert!(req.contains("cx=test-cx"), "missing cx: {req}");
            let body =
                r#"{"items":[{"title":"Mock","link":"https://mock.example/g","snippet":"hi"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).unwrap();
        });

        std::env::set_var("THEGAN_GOOGLE_SEARCH_URL", format!("http://{addr}/v1"));
        std::env::set_var("GOOGLE_SEARCH_API_KEY", "test-key");
        std::env::set_var("GOOGLE_SEARCH_CX", "test-cx");
        std::env::set_var("THEGAN_SEARCH_BACKENDS", "google");
        let out = search(&json!({"query": "mock", "count": 2}));
        std::env::remove_var("THEGAN_GOOGLE_SEARCH_URL");
        std::env::remove_var("GOOGLE_SEARCH_API_KEY");
        std::env::remove_var("GOOGLE_SEARCH_CX");
        std::env::remove_var("THEGAN_SEARCH_BACKENDS");
        server.join().unwrap();
        assert!(out.contains("https://mock.example/g"), "{out}");
        assert!(out.contains("Google"), "{out}");
    }

    /// A failed Google search must not echo the API key: the key sits in the
    /// request URL, and `reqwest`'s error text repeats that URL. The text ends
    /// up in the journal and in the result the model sees.
    #[test]
    fn a_failed_google_search_never_shows_the_key() {
        let _guard = SEARCH_ENV.lock().unwrap_or_else(|e| e.into_inner());
        // A port nobody listens on: the connect fails before any HTTP happens.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        std::env::set_var(
            "THEGAN_GOOGLE_SEARCH_URL",
            format!("http://127.0.0.1:{port}/v1"),
        );
        std::env::set_var("GOOGLE_SEARCH_API_KEY", "SECRET-GOOGLE-KEY");
        std::env::set_var("GOOGLE_SEARCH_CX", "test-cx");
        std::env::set_var("THEGAN_SEARCH_BACKENDS", "google");
        let out = search(&json!({"query": "mock", "count": 2}));
        std::env::remove_var("THEGAN_GOOGLE_SEARCH_URL");
        std::env::remove_var("GOOGLE_SEARCH_API_KEY");
        std::env::remove_var("GOOGLE_SEARCH_CX");
        std::env::remove_var("THEGAN_SEARCH_BACKENDS");
        assert!(!out.contains("SECRET-GOOGLE-KEY"), "key leaked: {out}");
        assert!(out.contains("<google>"), "URL not scrubbed: {out}");
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    /// Serve the given full HTTP responses in order on one loopback listener and
    /// return its address.
    fn mock_server(responses: Vec<String>) -> SocketAddr {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for response in responses {
                let (mut sock, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf);
                sock.write_all(response.as_bytes()).unwrap();
            }
        });
        addr
    }

    fn http_response(status: &str, headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    /// The check that lets a test reach its own mock server, which has to live
    /// on loopback — the very thing the real check refuses.
    fn loopback_check(url: Url) -> HopFuture {
        let host = url.host_str().unwrap_or_default().to_string();
        let port = url.port_or_known_default().unwrap();
        Box::pin(async move {
            let addr = SocketAddr::new(host.parse().unwrap(), port);
            Ok((host, addr))
        })
    }

    #[test]
    fn refuses_non_public_addresses() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.0.20",
            "169.254.169.254", // cloud metadata
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "192.0.2.1",
            "198.18.0.1",
            "198.51.100.7",
            "203.0.113.9",
            "240.0.0.1",
            "::1",
            "::",
            "fc00::1",
            "fe80::1",
            "2001:db8::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
        ] {
            let ip: IpAddr = ip.parse().unwrap();
            assert!(!is_public_ip(ip), "{ip} must not be reachable");
        }
        for ip in [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "2606:4700:4700::1111",
        ] {
            let ip: IpAddr = ip.parse().unwrap();
            assert!(is_public_ip(ip), "{ip} is a public address");
        }
    }

    #[test]
    fn refuses_internal_targets() {
        let rt = runtime();
        for url in [
            "http://127.0.0.1:8080/admin",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]:9000/",
            "http://[::ffff:169.254.169.254]/",
            "http://192.168.0.1/",
            "http://localhost/", // the name resolves to loopback
            "file:///etc/passwd",
        ] {
            let parsed = Url::parse(url).unwrap();
            let err = rt.block_on(check_hop(parsed)).expect_err(url);
            assert!(
                err.contains("refusing") || err.contains("not allowed"),
                "{url}: {err}"
            );
        }
        let parsed = Url::parse("http://1.1.1.1/").unwrap();
        let (host, addr) = rt.block_on(check_hop(parsed)).expect("a public literal");
        assert_eq!(host, "1.1.1.1");
        assert_eq!(addr.port(), 80);
    }

    #[test]
    fn follows_a_relative_redirect() {
        let addr = mock_server(vec![
            http_response("302 Found", "Location: /next\r\n", ""),
            http_response("200 OK", "Content-Type: text/plain\r\n", "second hop"),
        ]);
        let start = format!("http://{addr}/start");
        let rt = runtime();
        let (ctype, body) = rt
            .block_on(fetch_with(&start, loopback_check))
            .expect("the redirect is followed");
        assert_eq!(body, "second hop");
        assert!(ctype.contains("text/plain"), "{ctype}");
    }

    #[test]
    fn checks_a_redirect_target_before_connecting() {
        let addr = mock_server(vec![http_response(
            "302 Found",
            "Location: http://169.254.169.254/latest/meta-data/\r\n",
            "",
        )]);
        let start = format!("http://{addr}/start");
        let mock = start.clone();
        let rt = runtime();
        let err = rt
            .block_on(fetch_with(&start, move |url: Url| {
                // Only the mock itself is let through; the redirect target goes
                // through the real check, as it does in production.
                if url.as_str() == mock {
                    loopback_check(url)
                } else {
                    Box::pin(check_hop(url))
                }
            }))
            .expect_err("the metadata address must be refused");
        assert!(err.contains("169.254.169.254"), "{err}");
        assert!(err.contains("not a public address"), "{err}");
    }
}
