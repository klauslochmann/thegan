#!/usr/bin/env python3
"""Static site generator for thegan.klauslochmann.com -> ./dist"""
import os, html, datetime, subprocess
from PIL import Image, ImageDraw, ImageFont

BASE = "https://thegan.klauslochmann.com"
REPO = "https://github.com/klauslochmann/thegan"
# Single source of truth: the package version in Cargo.toml.
import re
_cargo = open(os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "Cargo.toml"), encoding="utf-8").read()
VERSION = re.search(r'^version\s*=\s*"([^"]+)"', _cargo, re.M).group(1)
TODAY = datetime.date.today().isoformat()
# sitemap/JSON-LD dates must reflect real content changes, not the build day.
try:
    LASTMOD = subprocess.check_output(
        ["git", "log", "-1", "--format=%cs", "--", "site/build.py"],
        cwd=os.path.dirname(os.path.dirname(os.path.abspath(__file__))),
        text=True,
    ).strip() or TODAY
except Exception:
    LASTMOD = TODAY
OUT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "dist")
os.makedirs(OUT, exist_ok=True)

CSS = """
:root{--bg:#07090f;--bg2:#0d1220;--card:#10172a;--line:#1f2a47;--fg:#e7ecf8;--mut:#93a0c0;--acc:#7c9cff;--acc2:#4ee0c0;--warm:#ffb86b}
*{box-sizing:border-box}html{scroll-behavior:smooth}
html,body{margin:0;max-width:100%;overflow-x:hidden;background:var(--bg);color:var(--fg);font:17px/1.65 -apple-system,BlinkMacSystemFont,"Segoe UI",Inter,Roboto,Helvetica,Arial,sans-serif;-webkit-font-smoothing:antialiased}
a{color:var(--acc);text-decoration:none}a:hover{text-decoration:underline}
code,pre,kbd{font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,"DejaVu Sans Mono",monospace}
.wrap{max-width:1080px;margin:0 auto;padding:0 24px}
.skip{position:absolute;left:-999px}.skip:focus{left:8px;top:8px;background:#fff;color:#000;padding:8px;z-index:9}
header.nav{position:sticky;top:0;z-index:5;backdrop-filter:blur(14px);background:rgba(7,9,15,.78);border-bottom:1px solid var(--line)}
header.nav .wrap{display:flex;align-items:center;justify-content:space-between;height:64px}
.brand{display:flex;align-items:center;gap:10px;font-weight:700;font-size:20px;color:var(--fg);letter-spacing:.2px}
.brand:hover{text-decoration:none}
nav a{color:var(--mut);margin-left:22px;font-size:15px}nav a:hover{color:var(--fg);text-decoration:none}
nav a.gh{color:var(--fg);border:1px solid var(--line);padding:7px 14px;border-radius:999px;background:var(--card)}
.hero{position:relative;overflow:hidden;padding:96px 0 72px;text-align:center}
.hero:before{content:"";position:absolute;inset:-200px -100px auto;height:640px;background:radial-gradient(600px 300px at 30% 40%,rgba(124,156,255,.28),transparent 70%),radial-gradient(500px 280px at 72% 30%,rgba(78,224,192,.2),transparent 70%);pointer-events:none}
.hero>.wrap{position:relative}
.pill{display:inline-block;border:1px solid var(--line);background:rgba(16,23,42,.8);color:var(--mut);padding:6px 14px;border-radius:999px;font-size:13px;letter-spacing:.3px;margin-bottom:26px}
.pill b{color:var(--acc2)}
h1{font-size:clamp(40px,7vw,76px);line-height:1.04;margin:0 0 22px;letter-spacing:-1.5px;font-weight:800}
h1 em{font-style:normal;background:linear-gradient(100deg,var(--acc),var(--acc2));-webkit-background-clip:text;background-clip:text;color:transparent}
.lead{max-width:720px;margin:0 auto 34px;font-size:clamp(18px,2.2vw,22px);color:var(--mut)}
.cta{display:flex;gap:14px;justify-content:center;flex-wrap:wrap}
.btn{display:inline-block;padding:14px 26px;border-radius:12px;font-weight:600;border:1px solid var(--line);color:var(--fg);background:var(--card)}
.btn.p{background:linear-gradient(100deg,var(--acc),#5b7bff);border-color:transparent;color:#06091a}
.btn:hover{text-decoration:none;transform:translateY(-1px)}
.stats{display:grid;grid-template-columns:repeat(4,1fr);gap:14px;margin:58px auto 0;max-width:860px}
.stat{background:rgba(16,23,42,.7);border:1px solid var(--line);border-radius:16px;padding:18px 10px}
.stat b{display:block;font-size:30px;letter-spacing:-.5px}.stat span{color:var(--mut);font-size:13px}
section{padding:76px 0}section.alt{background:linear-gradient(180deg,var(--bg2),var(--bg))}
h2{font-size:clamp(28px,4vw,42px);letter-spacing:-.8px;margin:0 0 14px;line-height:1.15}
h3{margin:0 0 8px;font-size:20px}
.sub{color:var(--mut);max-width:680px;margin:0 0 44px}
.grid{display:grid;grid-template-columns:repeat(3,1fr);gap:18px}
.card{background:var(--card);border:1px solid var(--line);border-radius:18px;padding:26px}
.card p{margin:0;color:var(--mut);font-size:15.5px}
.ico{width:42px;height:42px;border-radius:12px;display:grid;place-items:center;background:linear-gradient(135deg,rgba(124,156,255,.25),rgba(78,224,192,.2));margin-bottom:16px;font-size:21px}
.term{background:#05070d;border:1px solid var(--line);border-radius:16px;overflow:hidden;box-shadow:0 30px 80px rgba(0,0,0,.5);text-align:left}
.term .bar{display:flex;gap:7px;padding:12px 16px;background:#0b1020;border-bottom:1px solid var(--line)}
.term .bar i{width:11px;height:11px;border-radius:50%;background:#2a3557;display:block}
.term pre{margin:0;padding:22px;font-size:14.5px;line-height:1.7;overflow-x:auto;color:#cfd8f3}
.c{color:#5f6c92}.g{color:var(--acc2)}.b{color:var(--acc)}.w{color:var(--warm)}
.two{display:grid;grid-template-columns:1fr 1fr;gap:44px;align-items:center}
ul.chk{list-style:none;padding:0;margin:18px 0 0}ul.chk li{padding-left:30px;position:relative;margin:12px 0;color:var(--mut)}
ul.chk li:before{content:"✓";position:absolute;left:0;color:var(--acc2);font-weight:700}ul.chk b{color:var(--fg)}
table{width:100%;border-collapse:collapse;font-size:15px;background:var(--card);border:1px solid var(--line);border-radius:14px;overflow:hidden}
th,td{text-align:left;padding:12px 16px;border-bottom:1px solid var(--line);vertical-align:top}
th{background:#0b1020;color:var(--mut);font-weight:600;font-size:13px;text-transform:uppercase;letter-spacing:.6px}
tr:last-child td{border-bottom:0}td code,p code,li code{background:#0b1020;border:1px solid var(--line);padding:1px 6px;border-radius:6px;font-size:.88em;color:#cfe0ff}
.tblwrap{display:block;width:100%;max-width:100%;min-width:0;overflow-x:auto;-webkit-overflow-scrolling:touch}.wrap,.two,.grid,.card,.term,.cpw,.steps{min-width:0;max-width:100%}.two>*,.grid>*,.steps>*{min-width:0;max-width:100%}
table.cfg{table-layout:fixed}table.cfg th:nth-child(1){width:29%}table.cfg th:nth-child(2){width:8%}table.cfg th:nth-child(3){width:27%}table.cfg th:nth-child(4){width:36%}table.cfg code{white-space:normal;overflow-wrap:anywhere}
details{background:var(--card);border:1px solid var(--line);border-radius:14px;padding:18px 22px;margin:12px 0}
summary{cursor:pointer;font-weight:600;font-size:18px}details p{color:var(--mut);margin:12px 0 0}
.steps{counter-reset:s;display:grid;gap:18px}.steps .card{position:relative;padding-left:76px}
.steps .card:before{counter-increment:s;content:counter(s);position:absolute;left:24px;top:24px;width:34px;height:34px;border-radius:10px;background:linear-gradient(135deg,var(--acc),var(--acc2));color:#06091a;font-weight:800;display:grid;place-items:center}
footer{border-top:1px solid var(--line);padding:44px 0;color:var(--mut);font-size:14px}
footer .wrap{display:flex;justify-content:space-between;flex-wrap:wrap;gap:18px}footer a{color:var(--mut);margin-right:18px}
article{max-width:800px;margin:0 auto;padding:60px 24px 40px}article h1{font-size:clamp(34px,5vw,52px);letter-spacing:-1px}
article h2{margin-top:48px;font-size:30px}article p,article li{color:#c4cde6}article .crumbs{color:var(--mut);font-size:14px;margin-bottom:12px}
article pre{background:#05070d;border:1px solid var(--line);border-radius:12px;padding:16px;overflow-x:auto;font-size:14px}
.cpw{position:relative}.cpw>pre{padding-right:96px!important}
.cpb{position:absolute;top:10px;right:10px;background:#1a2342;color:var(--fg);border:1px solid var(--line);border-radius:8px;padding:6px 12px;font:600 13px/1 -apple-system,"Segoe UI",sans-serif;cursor:pointer}
.cpb:hover{background:#243059}.cpb.ok{color:var(--acc2);border-color:var(--acc2)}
@media(max-width:860px){.grid{grid-template-columns:1fr}.two{grid-template-columns:1fr}.stats{grid-template-columns:repeat(2,1fr)}nav a:not(.gh):not(.keep){display:none}.hero{padding:64px 0 48px}.cpw{padding-top:36px}.cpw .cpb{top:6px;right:6px;padding:5px 10px;font-size:12px}.cpw>pre{padding:12px 14px!important;white-space:pre-wrap;overflow-wrap:anywhere;word-break:normal}.term pre{white-space:pre-wrap;overflow-wrap:anywhere;overflow-x:hidden}.steps .card{padding-left:68px}.steps .card:before{left:20px}}
@media(max-width:520px){.hero .cpw>pre{font-size:13px}.wrap{padding:0 16px}.cpw{padding-top:34px}.card{padding:22px 18px}.steps .card{padding:20px 18px 20px 64px}.steps .card:before{left:16px;top:20px;width:30px;height:30px}h2{font-size:28px}article{padding:40px 18px 32px}article h2{font-size:26px}.toc{padding:12px 14px;font-size:13px}.term pre{font-size:13px;line-height:1.6}}
@media(max-width:400px){.hero .cpw>pre{font-size:12px}}
.toc{display:flex;flex-wrap:wrap;gap:8px 16px;background:var(--card);border:1px solid var(--line);border-radius:12px;padding:14px 18px;margin:18px 0;font-size:14px}.toc a{color:var(--mut)}.toc a:hover{color:var(--fg)}
@media(prefers-reduced-motion:no-preference){.btn{transition:transform .15s}}
"""

NAV = f"""<header class="nav"><div class="wrap"><a class="brand" href="/" aria-label="Thegan home"><svg width="30" height="30" viewBox="0 0 64 64" aria-hidden="true"><defs><linearGradient id="bmg" x1="0" y1="0" x2="1" y2="1"><stop offset="0" stop-color="#7c9cff"/><stop offset="1" stop-color="#4ee0c0"/></linearGradient></defs><rect width="64" height="64" rx="15" fill="#0d1220"/><rect x="1.5" y="1.5" width="61" height="61" rx="13.5" fill="none" stroke="url(#bmg)" stroke-width="3"/><path d="M18 20h28M32 20v26" stroke="url(#bmg)" stroke-width="7" stroke-linecap="round" fill="none"/></svg>thegan</a>
<nav aria-label="Main"><a href="/#features">Features</a><a href="/#providers">Providers</a><a class="keep" href="/#install">Install</a><a class="keep" href="/docs.html">Docs</a><a href="/memory.html">Memory</a><a href="/case.html">Case</a><a class="gh" href="{REPO}" rel="noopener">GitHub ↗</a></nav></div></header>"""

FOOT = f"""<footer><div class="wrap"><div><b style="color:var(--fg)">thegan</b> — a minimal AI agent in Rust with a local CLI and Telegram interface.<br>Dual-licensed MIT OR Apache-2.0 · © Klaus Lochmann</div>
<div><a href="/">Home</a><a href="/docs.html">Docs</a><a href="/memory.html">Memory design</a><a href="/case.html">Router case</a><a href="{REPO}" rel="noopener">Source</a><a href="{REPO}/issues" rel="noopener">Issues</a></div></div></footer>"""

JS = r'''<script>document.querySelectorAll("pre.cp,article pre").forEach(function(p){var w=document.createElement("div");w.className="cpw";p.parentNode.insertBefore(w,p);w.appendChild(p);var b=document.createElement("button");b.type="button";b.className="cpb";b.textContent="Copy";b.setAttribute("aria-label","Copy to clipboard");b.onclick=function(){var t=p.innerText.replace(/\s+$/,"");var done=function(){b.textContent="Copied ✓";b.classList.add("ok");setTimeout(function(){b.textContent="Copy";b.classList.remove("ok")},1800)};var failed=function(){b.textContent="Copy failed";setTimeout(function(){b.textContent="Copy"},1800)};var fallback=function(){var a=document.createElement("textarea");a.value=t;document.body.appendChild(a);a.select();var ok=false;try{ok=document.execCommand("copy")}catch(e){ok=false}a.remove();if(ok){done()}else{failed()}};if(navigator.clipboard&&window.isSecureContext){navigator.clipboard.writeText(t).then(done,fallback)}else{fallback()}};w.appendChild(b)});</script>'''

def head(title, desc, path, extra="", og_type="website"):
    url = BASE + path
    return f"""<!doctype html><html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>{html.escape(title)}</title>
<meta name="description" content="{html.escape(desc)}">
<meta name="robots" content="index, follow, max-image-preview:large, max-snippet:-1">
<link rel="canonical" href="{url}">
<link rel="icon" href="/favicon.svg" type="image/svg+xml">
<link rel="icon" href="/favicon-32.png" type="image/png" sizes="32x32">
<link rel="apple-touch-icon" href="/apple-touch-icon.png" sizes="180x180">
<meta name="theme-color" content="#07090f">
<meta name="author" content="Klaus Lochmann">
<meta property="og:type" content="{og_type}"><meta property="og:site_name" content="Thegan">
<meta property="og:title" content="{html.escape(title)}"><meta property="og:description" content="{html.escape(desc)}">
<meta property="og:url" content="{url}"><meta property="og:locale" content="en_US">
<meta property="og:image" content="{BASE}/og.png"><meta property="og:image:type" content="image/png">
<meta property="og:image:width" content="1200"><meta property="og:image:height" content="630">
<meta property="og:image:alt" content="Thegan — a minimal CLI and Telegram agent in Rust">
<meta name="twitter:card" content="summary_large_image"><meta name="twitter:title" content="{html.escape(title)}">
<meta name="twitter:description" content="{html.escape(desc)}"><meta name="twitter:image" content="{BASE}/og.png">
<style>{CSS}</style>{extra}</head><body><a class="skip" href="#main">Skip to content</a>{NAV}"""

import json
def ld(obj): return '<script type="application/ld+json">'+json.dumps(obj,ensure_ascii=False)+'</script>'

FAQ = [
 ("What is Thegan?","Thegan is a minimal AI agent written in Rust that you talk to through a local CLI or Telegram. It is, in effect, a Rust reimplementation of the Pi agent: the same turn loop, the same system-prompt structure and the same eleven built-in tools (bash, read, write, edit, grep, list, memory, web_search, web_fetch, send_file, spawn) — but small enough for a Raspberry Pi. It has small file-based memory and talks to OpenAI, Anthropic, Google or any model OpenRouter offers. The release binary is about 2.2 MB on ARM."),
 ("Does Thegan run on a Raspberry Pi?","Yes — that is what it is built for. Thegan ships a static 2.2 MB ARMv7 binary for 32-bit Raspberry Pi OS and an arm64 build for 64-bit systems. On a Raspberry Pi 3 Model B it uses about 2 MB of RAM at idle. Install it with: curl -fsSL https://thegan.klauslochmann.com/install.sh | sh"),
 ("Which Raspberry Pi models are supported?","Any Pi that runs Raspberry Pi OS or another Linux with systemd: Pi 2, 3, 4, 5, Zero 2 W and Pi 400. 32-bit systems use the ARMv7 build, 64-bit systems the arm64 build. The installer picks the right one automatically. The Pi Zero (ARMv6) and Pi 1 are not covered by the prebuilt binaries."),
 ("Does Thegan run on Windows?","Yes \u2014 there is a prebuilt x86_64 Windows binary. Install it in PowerShell with: irm https://thegan.klauslochmann.com/install.ps1 | iex. There is no systemd on Windows, so background jobs run through Task Scheduler, and the shell tool uses cmd.exe."),
 ("Why the name Thegan?","Thegan is the Old High German word for a retainer or sworn servant — a small, loyal helper. That is exactly the role the agent is designed for."),
 ("Which language models can Thegan use?","Thegan speaks to four vendors — OpenRouter (the default), OpenAI, Anthropic and Google. Pick one with THEGAN_PROVIDER and set that vendor's API key; the model is chosen with THEGAN_MODEL. Tool calling and the status footer work the same for all four; provider responses are streamed internally. The default is deepseek/deepseek-v4.1-flash via OpenRouter, and a cheaper utility model produces the live status summaries."),
 ("Can it send me files?","Yes. Ask for a file and the agent calls its send_file tool: document (default) sends the file as-is, photo renders a jpg/png inline. The upload is real multipart/form-data to sendDocument or sendPhoto, retried on 429/5xx, capped at THEGAN_MAX_SEND_MB (default 20 MB) with its own 240-second timeout. It posts to THEGAN_CHAT (or THEGAN_SEND_CHAT if you want files somewhere else). In the local CLI there is no chat, so the tool is not offered and the answer stays a path."),
 ("Can I send it photos and files?","Yes. Send a photo, document, voice note, audio, video or sticker and Thegan downloads it with getFile, saves it under THEGAN_UPLOAD_DIR, and adds the saved path to the prompt so the agent can open it with its tools. Images are additionally inlined as vision content, so a vision-capable model sees them directly; set THEGAN_VISION=off to send only the path. If a model rejects image input, the turn is retried once without the image."),
 ("Can Thegan search the web?","Yes \u2014 web_search finds pages and web_fetch reads one. Search runs the backends in the order you set with THEGAN_SEARCH_BACKENDS (default tavily,google,searxng,duckduckgo,wikipedia) and returns the first that has results: Tavily with TAVILY_API_KEY, Google Programmable Search with GOOGLE_SEARCH_API_KEY + GOOGLE_SEARCH_CX, a self-hosted SearxNG via THEGAN_SEARCH_URL, or the keyless DuckDuckGo Instant Answer and Wikipedia APIs. It works with no key at all, and gets a real search index once you add Tavily, Google or a SearxNG."),
 ("Is Thegan safe to run on my server?","Only the single Telegram chat configured in THEGAN_CHAT may talk to the bot, and stale messages are dropped. Tools run without a permission layer, so you should run it on a machine you trust and never expose it. The system prompt makes the agent ask for confirmation before it changes any state."),
 ("How does Thegan remember things?","Memory is two plain files: a small curated profile (core.md) that is injected into every turn, and an append-only searchable log (log.jsonl). Facts are distilled on compaction, on /new and on shutdown. There is no database and no vector store."),
 ("Does Thegan have a scheduler or sub-agents?","No sub-agents, by design — but long-running processes are supported. Recurring work can be a systemd timer or cron job that pipes a prompt into the local CLI (printf ... | thegan); the CLI never posts into Telegram. Work that is meant to outlive a single turn inside the chat — a build, a benchmark, a big download — uses the spawn tool (start/list/stop), which starts a detached long-running process, returns at once and logs the job under <memory dir>/jobs/. The service notices when it finishes, so no polling is needed."),
 ("What does it cost to run?","The binary itself is free and open source. You pay only for the model usage of the provider you pick — and Thegan gives full cost transparency: every LLM call is reported in your Telegram chat. Each reply ends with a status footer showing the turn's cost (including the live status summaries), and background work — memory distillation and curation — posts its own usage line with tokens and cost. Exact for OpenRouter, which reports it, and derived from your configured prices for the others; a call the provider did not price shows n/a (nothing ran) or unknown rather than looking free."),
 ("How do I find my Telegram chat id?","Message @userinfobot in Telegram — it replies with your numeric user id, which is what THEGAN_CHAT expects for a private chat. Put it in ~/.config/thegan/env next to the bot token and the provider key. The installer writes an env template with this hint included."),
 ("What license is Thegan under?","Thegan is dual-licensed under MIT or Apache-2.0, at your option."),
]

def home():
    sw = {"@context":"https://schema.org","@type":"SoftwareApplication","name":"Thegan",
      "alternateName":"thegan","applicationCategory":"DeveloperApplication","operatingSystem":"Linux (Raspberry Pi OS, ARMv7, arm64, x86_64), macOS, Windows (x86_64)",
      "description":"An AI agent built for the Raspberry Pi: one static binary, about 2 MB RAM at idle, a local CLI and Telegram interface, file-based memory, OpenAI, Anthropic, Google or OpenRouter models.",
      "url":BASE+"/","downloadUrl":REPO,"codeRepository":REPO,"programmingLanguage":"Rust",
      "license":"https://opensource.org/licenses/MIT","isAccessibleForFree":True,
      "offers":{"@type":"Offer","price":"0","priceCurrency":"USD"},
      "author":{"@type":"Person","name":"Klaus Lochmann","url":"https://klauslochmann.com"},
      "image":BASE+"/og.png"}
    site = {"@context":"https://schema.org","@type":"WebSite","name":"Thegan","url":BASE+"/","inLanguage":"en"}
    faq = {"@context":"https://schema.org","@type":"FAQPage","mainEntity":[{"@type":"Question","name":q,"acceptedAnswer":{"@type":"Answer","text":a}} for q,a in FAQ]}
    faq_html = "".join(f"<details><summary>{html.escape(q)}</summary><p>{html.escape(a)}</p></details>" for q,a in FAQ)
    h = head("Thegan — the AI agent built for Raspberry Pi (CLI, Telegram, Rust, 2 MB RAM)",
      "Thegan is an open-source AI agent built for the Raspberry Pi: one static 2.2 MB binary, about 2 MB RAM at idle, a local CLI and Telegram interface. Install with one command, even on a Pi 3.",
      "/", ld(sw)+ld(site)+ld(faq))
    return h + f"""
<main id="main">
<div class="hero"><div class="wrap">
<span class="pill"><b>Built for Raspberry Pi</b> · Rust · v{VERSION} · MIT OR Apache-2.0</span>
<h1>Your AI agent.<br><em>On your Raspberry Pi.</em></h1>
<p class="lead">Thegan is a self-hosted AI agent you control through a local CLI or Telegram: one static Rust binary, about 2&nbsp;MB of RAM at idle, no Docker, no database and no inbound ports — in effect, a Rust reimplementation of the <a href="https://github.com/earendil-works/pi" rel="noopener">Pi agent</a>.</p>
<div class="term" style="max-width:640px;margin:0 auto 26px"><pre class="cp">curl -fsSL https://thegan.klauslochmann.com/<wbr><span style="white-space:nowrap">install.sh | sh</span></pre></div>
<div class="cta"><a class="btn p" href="#install">Install Thegan</a><a class="btn" href="#raspberry-pi">Why Raspberry Pi</a><a class="btn" href="{REPO}" rel="noopener">View on GitHub ↗</a></div>
<div class="stats">
<div class="stat"><b>2.2 MB</b><span>static ARMv7 binary</span></div>
<div class="stat"><b>~2 MB</b><span>RAM at idle (Pi 3)</span></div>
<div class="stat"><b>0</b><span>runtimes or databases</span></div>
<div class="stat"><b>6</b><span>platforms prebuilt</span></div></div>
</div></div>

<section class="alt" aria-labelledby="use-cases"><div class="wrap"><h2 id="use-cases">A private assistant for real tasks</h2>
<p class="sub">Ask from the local CLI or Telegram. Thegan can inspect your machine, read files and search the web, while asking before it changes anything.</p>
<div class="grid">
<article class="card"><div class="ico">🖥️</div><h3>Diagnose your server</h3><p>“Why did the backup fail?” Thegan reads logs, checks disk space and explains what happened before suggesting a repair.</p></article>
<article class="card"><div class="ico">📎</div><h3>Send it a file</h3><p>Send a PDF, photo, voice note or log file in Telegram and ask for a summary or the important problems.</p></article>
<article class="card"><div class="ico">⏱️</div><h3>Run checks on schedule</h3><p>Use ordinary systemd timers or cron for recurring checks. Pipe a prompt into the local CLI; the Telegram service reports only what belongs in the chat.</p></article>
</div></div></section>

<section aria-labelledby="demo"><div class="wrap two">
<div><h2 id="demo">Chat in. Work done.</h2>
<p class="sub" style="margin-bottom:0">Message your own server like a colleague. Thegan shows a live plain-language status while tools run, then posts the finished answer and the exact cost.</p>
<ul class="chk"><li><b>One evolving message</b> — a live status while working, then the complete answer with Markdown converted to Telegram HTML.</li><li><b>Live status</b> from a cheap utility model while tools are running.</li><li><b>Never blocked</b> — <code>/stop</code> works even mid-turn; extra messages are queued.</li><li><b>Full cost transparency</b> — background model calls (status summaries, memory distillation) are reported in the chat too.</li></ul></div>
<figure style="margin:0"><img src="/assets/demo.svg" width="960" height="540" alt="Thegan answering a Telegram question about the system state on a Raspberry Pi, with a shell tool call and its cost" style="display:block;width:100%;height:auto;border:1px solid var(--line);border-radius:16px;background:#05070d"><figcaption style="margin-top:10px;color:var(--mut);font-size:14px">Reconstructed from a real Raspberry Pi run: three shell calls, 4.0 s, $0.001257. The terminal presentation is rendered, not a phone recording.</figcaption></figure></div></section>

<section id="raspberry-pi" aria-labelledby="pi"><div class="wrap two">
<div><h2 id="pi">Made for the Pi in your drawer</h2>
<p class="sub" style="margin-bottom:0">Most AI agents want Node, Python, Docker and a gigabyte of RAM. Thegan runs on a Raspberry Pi 3 Model B with 1&nbsp;GB — and barely notices.</p>
<ul class="chk"><li><b>One static binary.</b> No runtime, no libc surprises — prebuilt for 32-bit Raspberry Pi OS (ARMv7), 64-bit (arm64) and x86_64, plus a Windows (x86_64) build.</li><li><b>~2 MB RAM idle.</b> Measured on a Pi 3 Model B running Raspberry Pi OS (Debian 13): about 2&nbsp;MB resident, 5 threads, near-zero CPU while waiting.</li><li><b>No inbound ports.</b> Telegram long-polling goes outbound only — no port forwarding, no dynamic DNS, no TLS certificates.</li><li><b>Runs forever.</b> A systemd user unit with linger starts it at boot and restarts it on failure.</li><li><b>SD-card friendly.</b> Memory is two small text files; no database writes hammering your card.</li><li><b>The model runs in the cloud.</b> Your Pi is the hands, the model provider is the brain — a reply costs a fraction of a cent.</li></ul><p style="margin-top:22px"><a class="btn" href="/case.html">Case: Thegan on a home router →</a></p></div>
<div class="term" role="img" aria-label="Installing Thegan on a Raspberry Pi"><div class="bar"><i></i><i></i><i></i></div><pre><span class="c">pi@raspberrypi:~$</span> curl -fsSL https://thegan.klauslochmann.com/install.sh | sh
thegan: downloading thegan-armv7-unknown-linux-musleabihf ...
thegan: installed to ~/.local/bin/thegan
thegan: systemd user unit installed (~/.config/systemd/user/thegan.service)
thegan: env template written to ~/.config/thegan/env.example

<span class="c">pi@raspberrypi:~$</span> systemctl --user daemon-reload
<span class="c">pi@raspberrypi:~$</span> systemctl --user enable --now thegan
<span class="c">pi@raspberrypi:~$</span> ps -o rss,cmd -C thegan
<span class="g">  RSS CMD</span>
<span class="g"> 2088 thegan --serve</span></pre></div></div></section>

<section class="alt" id="features" aria-labelledby="f"><div class="wrap"><h2 id="f">Small on purpose — perfect for small hardware</h2>
<p class="sub">Every feature earns its place. Everything else is left to the tools you already trust — Linux, systemd and plain files.</p>
<div class="grid">
<article class="card"><div class="ico">🦀</div><h3>100% Rust</h3><p>Only tokio, reqwest, serde and serde_json. No framework, no SDK — the Telegram Bot API and every model provider are hand-rolled.</p></article>
<article class="card"><div class="ico">🔁</div><h3>A Rust port of the Pi agent</h3><p>The turn loop, the tool set and the system-prompt structure are the <a href="https://github.com/earendil-works/pi" rel="noopener">Pi agent</a>'s, reimplemented in Rust: one turn loop with a hard <code>max_turns</code> cap, and a batch of independent tool calls runs at the same time with results in call order. Easy to read, easy to audit.</p></article>
<article class="card"><div class="ico">🌐</div><h3>Web search, built in</h3><p><code>web_search</code> and <code>web_fetch</code>: Tavily, Google Programmable Search, your own SearxNG, DuckDuckGo or Wikipedia — tried in the order you set. No extra service, and no scraping of the big engines.</p></article>
<article class="card"><div class="ico">🧠</div><h3>File-based memory</h3><p>A curated <code>core.md</code> injected every turn plus a searchable <code>log.jsonl</code>. No database, no embeddings — just files you can <code>grep</code>.</p></article>
<article class="card"><div class="ico">📎</div><h3>Files in, files out</h3><p>Send a photo, PDF or voice note and Thegan fetches it, saves it and drops its path into the prompt. Images go straight to a vision model — no extra service.</p></article>
<article class="card"><div class="ico">🛡️</div><h3>Locked to one chat</h3><p>Only the chat in <code>THEGAN_CHAT</code> may talk to the bot. Stale messages are dropped. State changes need confirmation first.</p></article>
<article class="card"><div class="ico">⏱️</div><h3>No sub-agents, long-running processes</h3><p>No sub-agents, by design. But long-running processes are supported: <code>spawn</code> starts a detached job that outlives the turn, logs it under <code>&lt;memory dir&gt;/jobs/</code> and reports back when it finishes. Recurring work can be a systemd timer or cron job that pipes a prompt into the local CLI; it never posts into Telegram.</p></article>
<article class="card"><div class="ico">🔌</div><h3>Bring your own model</h3><p>OpenAI, Anthropic, Google or any model OpenRouter offers. One <code>THEGAN_PROVIDER</code> switch, no code changes.</p></article>
<article class="card"><div class="ico">🧾</div><h3>Full cost transparency</h3><p>Every LLM call is accounted for: Telegram replies and the CLI stderr end with provider, model, context fill and the turn's real cost, and background jobs, memory distillation and curation produce their own usage lines. Nothing is billed silently.</p></article>
</div></div></section>

<section id="providers" aria-labelledby="pv"><div class="wrap"><h2 id="pv">Bring your own model</h2>
<p class="sub">One internal shape, four vendor APIs. Set <code>THEGAN_PROVIDER</code> and that vendor's key — tool calling, streamed provider handling and the status footer behave the same for all of them. The default is OpenRouter, so nothing changes if you do nothing.</p>
<div class="tblwrap"><table><thead><tr><th><code>THEGAN_PROVIDER</code></th><th>Key environment variable</th><th>Example model</th></tr></thead><tbody>
<tr><td><code>openrouter</code> (default)</td><td><code>OPENROUTER_API_KEY</code></td><td><code>deepseek/deepseek-v4.1-flash</code></td></tr>
<tr><td><code>openai</code></td><td><code>OPENAI_API_KEY</code></td><td><code>gpt-6-luna</code></td></tr>
<tr><td><code>anthropic</code></td><td><code>ANTHROPIC_API_KEY</code></td><td><code>claude-haiku-5-5</code></td></tr>
<tr><td><code>google</code></td><td><code>GOOGLE_API_KEY</code> or <code>GEMINI_API_KEY</code></td><td><code>gemini-3.8-flash</code></td></tr>
</tbody></table></div>
<p style="margin-top:18px;color:var(--mut)">Set the model with <code>THEGAN_MODEL</code> using the vendor's own model id. Only OpenRouter reports a per-request cost; for the others the footer's <code>$</code> figure needs <code>THEGAN_PRICE_IN</code>/<code>THEGAN_PRICE_OUT</code>. Endpoints can be redirected with <code>THEGAN_OPENROUTER_URL</code>, <code>THEGAN_OPENAI_URL</code>, <code>THEGAN_ANTHROPIC_URL</code> or <code>THEGAN_GOOGLE_URL</code>.</p></div></section>

<section class="alt" id="install" aria-labelledby="i"><div class="wrap"><h2 id="i">Running in five minutes</h2>
<p class="sub">On a Raspberry Pi or any Linux box. You need a model API key — OpenAI, Anthropic, Google or OpenRouter. The Telegram service additionally needs a bot token; the local CLI does not. No Rust toolchain required.</p>
<div class="steps">
<div class="card"><h3>Install</h3><p>One line, prebuilt static binary for Linux, macOS and Windows (checksum-verified):</p><div class="term" style="margin-top:14px"><pre class="cp">curl -fsSL https://thegan.klauslochmann.com/install.sh | sh</pre></div><p style="margin-top:10px;color:var(--mut)">Windows (PowerShell):</p><div class="term"><pre class="cp">irm https://thegan.klauslochmann.com/install.ps1 | iex</pre></div><p style="margin-top:14px">Prefer to build it yourself? <code>cargo install --git {REPO}</code> works too. Binaries are also on the <a href="{REPO}/releases/latest" rel="noopener">releases page</a>.</p></div>
<div class="card"><h3>Configure</h3><p>Create a bot with <a href="https://t.me/BotFather" rel="noopener nofollow">@BotFather</a>, then put the two secrets and your chat ID into <code>~/.config/thegan/env</code> (the installer leaves a template at <code>env.example</code>).</p><p style="margin-top:10px;color:var(--mut)">Your chat ID: message <a href="https://t.me/userinfobot" rel="noopener nofollow">@userinfobot</a> in Telegram — it replies with your numeric id.</p><div class="term" style="margin-top:14px"><pre class="cp">TELEGRAM_TOKEN=123456:ABC…
OPENROUTER_API_KEY=sk-or-…   # or OPENAI_API_KEY / ANTHROPIC_API_KEY / GOOGLE_API_KEY
THEGAN_CHAT=&lt;your chat id&gt;</pre></div></div>
<div class="card"><h3>Run</h3><p>Start the Telegram listener with <code>thegan --serve</code>, or run <code>thegan</code> for the local CLI. On Linux, <code>install.sh</code> already placed the systemd user unit and an env template.</p><div class="term" style="margin-top:14px"><pre class="cp">thegan --serve
<span class="c"># local one-off prompt, no Telegram involved</span>
printf '%s\n' "summarize the last backup log" | thegan
<span class="c"># message into the running agent</span>
thegan --send "continue with the previous task"</pre></div><p style="margin-top:14px;color:var(--mut)">Keep it running:</p><div class="term"><pre class="cp">systemctl --user daemon-reload
loginctl enable-linger $USER
systemctl --user enable --now thegan</pre></div></div>
</div><p style="margin-top:26px;color:var(--mut)">All settings are listed in the <a href="/docs.html">documentation</a>.</p></div></section>

<section aria-labelledby="w"><div class="wrap"><h2 id="w">How it compares</h2>
<p class="sub">Thegan trades breadth for clarity. If you want a multi-channel platform, look elsewhere; if you want a small agent you fully understand, read on.</p>
<div class="tblwrap"><table><thead><tr><th>Aspect</th><th>Thegan</th><th>Typical agent frameworks</th></tr></thead><tbody>
<tr><td>Channels</td><td>Local CLI + Telegram</td><td>Many</td></tr>
<tr><td>Dependencies</td><td>4 crates</td><td>Dozens to hundreds</td></tr>
<tr><td>Memory</td><td>Two plain files</td><td>Database / vector store</td></tr>
<tr><td>Scheduling</td><td>systemd timers</td><td>Built-in scheduler</td></tr>
<tr><td>Sub-agents</td><td>None, by design</td><td>Common</td></tr>
<tr><td>RAM at idle</td><td>~2 MB (measured on a Pi 3)</td><td>Hundreds of MB (Node/Python runtime)</td></tr>
<tr><td>Providers</td><td>OpenAI, Anthropic, Google, OpenRouter</td><td>Many SDKs</td></tr>
</tbody></table></div></div></section>

<section class="alt" aria-labelledby="q"><div class="wrap" style="max-width:820px"><h2 id="q">Frequently asked questions</h2><div style="margin-top:28px">{faq_html}</div></div></section>

<section aria-labelledby="n"><div class="wrap" style="text-align:center"><h2 id="n">Meet your thegan.</h2>
<p class="lead" style="margin-bottom:28px">Free, open source and small enough to read in an evening.</p>
<div class="cta"><a class="btn p" href="{REPO}" rel="noopener">Star on GitHub ↗</a><a class="btn" href="/docs.html">Read the docs</a></div></div></section>
</main>{FOOT}{JS}</body></html>"""

ENV = [
("TELEGRAM_TOKEN","serve","—","Bot token from @BotFather; only --serve/--curate/--check require it."),
("THEGAN_ENV_FILE","no","~/.config/thegan/env","Env file loaded by manual CLI/service invocations; variables already in the environment win."),
("THEGAN_INSTALL_DIR","no","~/.local/bin","Where install.sh (or %LOCALAPPDATA%\\Programs\\thegan on Windows via install.ps1) puts the binary; read by the installer only."),
("THEGAN_PROVIDER","no","openrouter","openrouter, openai, anthropic or google."),
("OPENROUTER_API_KEY","yes","—","Key for the chosen provider (see above)."),
("OPENAI_API_KEY / ANTHROPIC_API_KEY / GOOGLE_API_KEY","—","—","Set the one for your provider; Google also accepts GEMINI_API_KEY."),
("THEGAN_CHAT","serve*","—","The one chat allowed to use the bot (*unless THEGAN_ALLOW_ANY=1); the local CLI does not use it."),
("THEGAN_ALLOW_ANY","no","0","1 lets any chat use the bot — dangerous; skips the THEGAN_CHAT check."),
("THEGAN_MODEL","no","deepseek/deepseek-v4.1-flash","Main model for the agent loop."),
("THEGAN_MODELS","no","—","Comma-separated [provider:]model entries offered by /model; unset means just THEGAN_MODEL."),
("THEGAN_SUMMARY_FIRST","no","10","Seconds before the first live status summary of a turn."),
("THEGAN_SUMMARY_INTERVAL","no","15","Seconds between further live status summaries."),
("THEGAN_MAX_TOKENS","no","4096","Token cap; Anthropic requires it, Gemini uses it when set."),
("THEGAN_REASONING","no","—","off asks a reasoning model to omit its reasoning tokens; unset leaves the provider default."),
("THEGAN_REASONING_EFFORT","no","—","The effort to ask for, one provider-neutral spelling translated per backend (OpenRouter reasoning.effort, OpenAI reasoning_effort), e.g. high."),
("THEGAN_ENDPOINT","no","—","Generic endpoint override for every provider; a provider's own THEGAN_*_URL wins. For Google it replaces the base URL."),
("THEGAN_HEADERS","no","—","Extra request headers, ;-separated Name: value pairs, for a gateway that wants one."),
("THEGAN_INSECURE_TLS","no","off","Any value but 0/false/no/off stops verifying TLS certificates; for a self-signed endpoint on a private network."),
("THEGAN_DEBUG_DIR","no","—","Dump every request and response as JSON here, credentials stripped, for a bug report."),
("THEGAN_UTILITY_MODEL","no","google/gemma-4-26b-a4b-it","Cheap model for live status summaries; empty disables them."),
("THEGAN_LANGUAGE","no","OS locale, else en","Language the status line and the /jobs descriptions are written in, as a short code (de, fr, en, \u2026). Unset, the OS locale decides (LC_ALL, LC_MESSAGES, LANG, LANGUAGE); if that names no language either, English is used."),
("THEGAN_MAX_TURNS","no","50","Hard cap on tool-call turns per message."),
("THEGAN_CONTEXT_WINDOW","no","\u2014","The context budget to work within, in tokens. Not necessarily the model's maximum: a model can be good to 1M and sloppy past 200k, and the useful number is the one to stay under. Set, the compaction trigger is derived as this budget minus THEGAN_COMPACT_RESERVE. Unset, the trigger is THEGAN_COMPACT_AT, and Thegan warns at startup when that is only the built-in default."),
("THEGAN_COMPACT_RESERVE","no","16384","Tokens kept free under the context window so the summary request itself still fits."),
("THEGAN_COMPACT_AT","no","100000","The token threshold that triggers history compaction, stated outright. Wins over the value derived from THEGAN_CONTEXT_WINDOW, so THEGAN_COMPACT_AT=100000 against a 1M model means exactly that."),
("THEGAN_BASH_TIMEOUT","no","60","Seconds before a bash tool call is killed."),
("THEGAN_TURN_TIMEOUT","no","300","Seconds before a stuck turn is force-stopped."),
("THEGAN_STREAM_STALL","no","60","Seconds before a stalled model stream is aborted."),
("THEGAN_MAX_AGE","no","600","Telegram messages older than this many seconds are dropped."),
("THEGAN_VISION","no","on","Send received images to the model as vision content; off sends only the saved path."),
("THEGAN_UPLOAD_DIR","no","$XDG_DATA_HOME/thegan/uploads","Where received attachments are saved."),
("THEGAN_MAX_UPLOAD_MB","no","20","Largest attachment to download, in MB (Telegram's bot limit)."),
("THEGAN_SEND_CHAT","no","the THEGAN_CHAT chat","Chat the send_file tool uploads to; unset means the allowed chat. No chat, no tool."),
("THEGAN_MAX_SEND_MB","no","20","Largest file send_file will upload, in MB."),
("TAVILY_API_KEY","no","—","Tavily search key; enables the first web-search backend."),
("GOOGLE_SEARCH_API_KEY + GOOGLE_SEARCH_CX","no","—","Google Programmable Search key and engine id; enables the Google backend."),
("THEGAN_SEARCH_BACKENDS","no","tavily,google,searxng,duckduckgo,wikipedia","Order in which web-search backends are tried."),
("THEGAN_SEARCH_URL","no","—","Base URL of a self-hosted SearxNG instance."),
("THEGAN_WEB_TIMEOUT","no","20","Seconds per web request."),
("THEGAN_WEB_MAX_CHARS","no","20000","Cap on the text web_fetch returns."),
("THEGAN_MCP_SERVERS","no","—","Semicolon-separated MCP servers: name=stdio:cmd args or name=http://host/mcp#token."),
("THEGAN_MCP_TIMEOUT","no","120","Seconds per MCP call."),
("THEGAN_MCP_CONNECT_TIMEOUT","no","20","Seconds to connect and negotiate with an MCP server."),
("THEGAN_MCP_TIMEOUT_&lt;NAME&gt;","no","—","Per-server override of THEGAN_MCP_TIMEOUT (name uppercased, - becomes _)."),
("THEGAN_MCP_MAX_TOOLS","no","64","Most tools accepted from one MCP server; the rest are skipped."),
("THEGAN_STATUS","no","on","Set to off to hide the status footer."),
("THEGAN_JOB_NOTIFY","no","on","Telegram notice when a spawn job stops running; off mutes it."),
("THEGAN_BOOT_NOTICE","no","on","Short chat notice on boot: version, model, pid and whether the previous run exited cleanly."),
("THEGAN_SOCKET","no","/tmp/thegan.sock","Unix socket (or loopback port file) that --send talks to; default /tmp/thegan.sock, %TEMP%\\thegan.sock on Windows."),
("THEGAN_DAILY_BUDGET","no","—","Report-only daily spend budget in USD; the footer shows today's cost and one chat notice per day is sent when it is exceeded. Turns are never blocked."),
("THEGAN_COST_MAX","no","2000","Lines kept in cost.jsonl before the oldest move to cost.1.jsonl."),
("THEGAN_TOOLS","no","—","Comma-separated allow-list of tool names the agent may use; unset means every tool the process can offer. A trailing * matches a family, so mcp__* reaches every MCP tool. --tools overrides it."),
("THEGAN_NO_TOOLS","no","—","Comma-separated deny-list, applied after the allow-list so it always wins. --no-tools overrides it."),
("THEGAN_LOG","no","info","quiet, info or debug."),
("THEGAN_MEMORY","no","core+log","off, core or core+log."),
("THEGAN_MEMORY_DIR","no","$XDG_DATA_HOME/thegan","Where core.md and log.jsonl live."),
("THEGAN_CURATE_AUTO","no","1","0 stages core.candidate.md for /approve."),
]
CMDS = [("/stop","Cancel the running turn immediately, even mid-turn; the reply names how many queued messages were dropped."),("/new [forget]","Start a fresh session. The history is dropped, but durable facts are distilled first \u2014 /new forget skips that. Telegram replies immediately and distills in the background; the CLI waits and prints the result. Neither form changes existing memory."),("/compact","Compress the history into a summary now, instead of waiting for the token threshold."),("/model [n|id]","List the models in THEGAN_MODELS and switch between them (/model 2 or /model provider:model). Telegram remembers the choice and resumes it on the next start; the CLI starts from THEGAN_MODEL and keeps a switch for this session only. Entries without a provider: prefix use THEGAN_PROVIDER."),("/memory","Show the curated profile, its byte size, and the log statistics \u2014 including whether the log is switched off (THEGAN_MEMORY=core)."),("/cost [days]","What the last N days (default 7) of model calls cost, per day and by source \u2014 turn, compact, distill, curate, summary, jobs \u2014 read back from cost.jsonl (and cost.1.jsonl after a rotation), plus today\u2019s spend against THEGAN_DAILY_BUDGET. Calls the provider did not price are counted and named. Day boundaries are UTC, matching the log."),("/status","Uptime, active model, the last turn, history size and today\u2019s spend (UTC day)."),("/jobs [all]","The spawn job list, newest first: name, state and a one-line description (falling back to the shortened command). Default is running jobs only; all adds the finished ones, up to 25 lines."),("/mcp","One line per configured MCP server: transport, tool count and whether its session is connected. Says so explicitly when THEGAN_MCP_SERVERS is set but unusable."),("/remember &lt;text&gt;","Append a durable fact to the log."),("/forget &lt;id|text&gt;","Remove matching log entries."),("/promote &lt;id&gt;","Stage a log entry for the curated profile."),("/approve \u00b7 /reject","Apply or discard the candidate profile (only with THEGAN_CURATE_AUTO=0)."),("/help","List the commands of this channel \u2014 generated from the same table the parser uses, so it cannot drift.")]

def docs():
    rows = "".join(f"<tr><td><code>{a}</code></td><td>{b}</td><td><code>{html.escape(c)}</code></td><td>{html.escape(d)}</td></tr>" for a,b,c,d in ENV)
    cm = "".join(f"<tr><td><code>{a}</code></td><td>{b}</td></tr>" for a,b in CMDS)
    bc = {"@context":"https://schema.org","@type":"BreadcrumbList","itemListElement":[
      {"@type":"ListItem","position":1,"name":"Thegan","item":BASE+"/"},
      {"@type":"ListItem","position":2,"name":"Documentation","item":BASE+"/docs.html"}]}
    art = {"@context":"https://schema.org","@type":"TechArticle","headline":"Thegan documentation","url":BASE+"/docs.html","inLanguage":"en","dateModified":LASTMOD,"author":{"@type":"Person","name":"Klaus Lochmann"}}
    toc = """<nav class="toc" aria-label="Sections"><a href="#usage">Usage</a><a href="#providers">Providers</a><a href="#config">Configuration</a><a href="#commands">Chat commands</a><a href="#tools">Tools</a><a href="#jobs">Long jobs</a><a href="#attachments">Attachments</a><a href="#web">Web search</a><a href="#mcp">MCP</a><a href="#costs">Costs</a><a href="#daily">Daily maintenance</a><a href="#raspberry-pi">Raspberry Pi</a><a href="#windows">Windows</a><a href="#systemd">systemd</a><a href="#upgrade">Upgrade &amp; uninstall</a><a href="#security">Security</a></nav>"""
    return head("Thegan documentation — configuration, commands and systemd","Install, configure and operate Thegan: the local CLI, environment variables, Telegram chat commands and systemd units.","/docs.html",ld(bc)+ld(art),"article")+f"""
<main id="main"><article><div class="crumbs"><a href="/">Thegan</a> › Documentation</div>
<h1>Documentation</h1>
{toc}
<p>Thegan is a single binary with a local CLI and a separate Telegram service. Everything is configured through environment variables. Manual invocations read <code>~/.config/thegan/env</code> when present (existing environment wins; <code>THEGAN_ENV_FILE</code> overrides the path), the same file the systemd unit uses. The full reference lives in the <a href="{REPO}#readme" rel="noopener">README</a>.</p>
<h2 id="usage">Usage</h2>
<pre>thegan                               # local CLI (default); Telegram stays off
thegan --serve                       # long-running Telegram listener
thegan --send "continue the task"   # message into the running agent
thegan --curate                      # fold staged memory into core.md; report to THEGAN_CHAT
thegan --check                       # validate Telegram config, no network
thegan --version                     # print the version</pre>
<p>The local CLI needs neither <code>TELEGRAM_TOKEN</code> nor <code>THEGAN_CHAT</code>. It reads prompts from stdin, writes answers to stdout and sends tool activity, logs and the cost footer to stderr. It supports <code>/new</code>, <code>/compact</code>, <code>/model</code>, <code>/memory</code>, <code>/cost</code>, <code>/status</code>, <code>/jobs</code>, <code>/mcp</code>, <code>/remember</code>, <code>/forget</code>, <code>/promote</code>, <code>/approve</code>, <code>/reject</code>, <code>/help</code> and <code>/exit</code>. Ctrl-C stops a running turn; at the prompt it exits immediately without shutdown distillation.</p>
<h2 id="providers">Model providers</h2>
<p>Thegan talks to four vendors through one internal message format. Choose with <code>THEGAN_PROVIDER</code> (<code>openrouter</code> — the default — <code>openai</code>, <code>anthropic</code> or <code>google</code>) and set that vendor's API key. Tool calling, streamed provider handling and the status footer work identically for all four; the agent loop never has to know which vendor it is talking to.</p>
<pre>THEGAN_PROVIDER=anthropic
ANTHROPIC_API_KEY=sk-ant-…
THEGAN_MODEL=claude-haiku-5-5</pre>
<p>Use the vendor's own model id in <code>THEGAN_MODEL</code>. Anthropic requires a token cap — <code>THEGAN_MAX_TOKENS</code>, default 4096. Only OpenRouter reports a per-request cost; for the others, set <code>THEGAN_PRICE_IN</code>/<code>THEGAN_PRICE_OUT</code> if you want the footer's cost figure.</p>
<h2 id="config">Configuration</h2>
<div class="tblwrap"><table class="cfg"><thead><tr><th>Variable</th><th>Req.</th><th>Default</th><th>Meaning</th></tr></thead><tbody>{rows}</tbody></table></div>
<p>More options (timeouts, retries, memory limits, price fallbacks) are documented in <code>contrib/env.example</code>.</p>
<h2 id="commands">Chat commands</h2>
<p>Both channels share one parser and strict argument validation. Unknown command-like <code>/words</code> are rejected with a hint to <code>/help</code>; path-like slash text stays a prompt. <code>/start</code> is an alias for <code>/help</code>.</p>
<div class="tblwrap"><table><thead><tr><th>Command</th><th>What it does</th></tr></thead><tbody>{cm}</tbody></table></div>
<h2 id="tools">Built-in tools</h2>
<p><code>bash</code>, <code>read</code>, <code>write</code>, <code>edit</code>, <code>grep</code>, <code>list</code>, <code>memory</code>, <code>web_search</code>, <code>web_fetch</code>, <code>send_file</code> and <code>spawn</code> — plus every tool of a configured MCP server (see <a href="#mcp">MCP servers</a>). <code>send_file</code> is the exception to "always on": it needs a chat, so the Telegram service offers it and the local CLI does not. <code>read</code>, <code>grep</code> and <code>list</code> are read-only and resolve their paths against a root; a host that embeds the loop can confine them to an explicit file list, so a run only sees the files it was given. Tool results are capped at roughly 2000 lines / 50 KB, and <code>bash</code> is killed — the whole process group — after <code>THEGAN_BASH_TIMEOUT</code> seconds, so one huge command can neither flood the context nor leave orphans behind.</p>
<h2 id="jobs">Long-running jobs</h2>
<p>A turn is bounded: <code>bash</code> dies after <code>THEGAN_BASH_TIMEOUT</code> seconds (default 60) and the turn is force-stopped after <code>THEGAN_TURN_TIMEOUT</code> (default 300). Work that needs longer — a build, a benchmark, a large download — goes through the <code>spawn</code> tool:</p>
<ul><li><code>spawn action=start name=build command="cargo build --release"</code> runs the command in its own session and returns at once.</li><li><code>spawn action=list</code> shows every job with its status and the tail of its log; the exit code lands in the job directory.</li><li><code>spawn action=stop name=build</code> kills the job's process group.</li></ul>
<p>Jobs live under <code>&lt;memory dir&gt;/jobs/&lt;name&gt;/</code> (log, pid, command, exit code); at most 8 run at once, and names are limited to letters, digits, <code>-</code> and <code>_</code>. The job directory is the durable record — read the full log with the <code>read</code> tool.</p>
<p>Nobody has to poll: when a job stops running, the running service posts <code>⚙️ spawned job &lt;name&gt; just finished (exit 0). Have a look.</code> into the chat, which the agent picks up as a normal turn. Jobs that finish in the same poll share one notice, so a batch of endings costs one agent turn. A job that vanished without an exit code — killed, OOM, crashed — is reported just the same, and <code>spawn action=stop</code> ones are labelled as stopped. A job whose wrapper exited while background children are still alive is reported with that caveat. Jobs that reached a terminal state before the service started are marked as reported and never replayed; <code>THEGAN_JOB_NOTIFY=off</code> turns the notices off.</p>
<p>Delivery is <b>at least once</b>: the job is marked as reported only after its notice is queued, so a crash in between can repeat a notice but cannot lose one. <code>spawn</code> is <b>Unix only</b>; on macOS jobs run, but leftover processes in a finished job's session cannot be detected. The provided systemd unit uses <code>KillMode=process</code>, so jobs survive a service restart or a binary swap. The trade-off is that <code>systemctl --user stop thegan</code> leaves jobs running — stop them with <code>spawn action=stop</code>. The installer never overwrites an existing unit; on a host installed before this change, add <code>KillMode=process</code> to <code>~/.config/systemd/user/thegan.service</code> and run <code>systemctl --user daemon-reload</code>.</p>
<h2 id="attachments">Attachments</h2>
<p>Send a photo, document, voice note, audio, video or sticker and Thegan fetches it with <code>getFile</code>, saves it under <code>THEGAN_UPLOAD_DIR</code> and appends the saved path to the prompt, so the agent can open it with its own tools. A caption, if present, becomes the question. Attachments larger than <code>THEGAN_MAX_UPLOAD_MB</code> (default 20 MB — Telegram's own bot limit) are refused with a short notice.</p>
<p>In the other direction the agent sends files itself: the <code>send_file</code> tool uploads a local file or image into the chat as a document or a photo, so a request for a log, a chart or a config ends with a file you can open on the phone instead of a path. The upload is a hand-rolled multipart request to <code>sendDocument</code>/<code>sendPhoto</code>, retried up to three times, capped at <code>THEGAN_MAX_SEND_MB</code> (default 20 MB, deliberately below the API limits) and available only where a chat exists — the local CLI never offers it. See the chat in more detail in the FAQ.</p>
<p>Images are additionally sent to the model as inline vision content. Set <code>THEGAN_VISION=off</code> to send only the path — useful for a text-only model or to avoid image tokens. If a model rejects image input, the turn is retried once automatically without the image.</p>
<h2 id="web">Web search</h2>
<p>Two tools reach the web. <code>web_fetch</code> downloads any http(s) URL and returns its readable text (HTML stripped of tags and scripts) — no key needed. <code>web_search</code> walks a configurable, ordered list of backends (<code>THEGAN_SEARCH_BACKENDS</code>, default <code>tavily,google,searxng,duckduckgo,wikipedia</code>) and returns the first that has results; a backend that is not configured is skipped.</p>
<ul><li><b>Tavily</b> — a real web search; set <code>TAVILY_API_KEY</code>.</li><li><b>Google Programmable Search</b> — the Custom Search JSON API; set <code>GOOGLE_SEARCH_API_KEY</code> and <code>GOOGLE_SEARCH_CX</code>.</li><li><b>SearxNG</b> — your own instance via <code>THEGAN_SEARCH_URL</code> (e.g. <code>http://127.0.0.1:8080</code>), queried with <code>format=json</code>.</li><li><b>DuckDuckGo Instant Answer</b> and <b>Wikipedia</b> — no key, so search still works with nothing configured.</li></ul>
<p>The public search engines now sit behind JavaScript/bot walls, so Tavily, Google or a self-hosted SearxNG is the reliable path; the two keyless backends are the fallback. <code>web_fetch</code> output is trimmed to <code>THEGAN_WEB_MAX_CHARS</code>.</p>
<h2 id="mcp">MCP servers</h2>
<p>Thegan can call tools from external <a href="https://modelcontextprotocol.io" rel="noopener nofollow">Model Context Protocol</a> servers. Off by default: with no <code>THEGAN_MCP_SERVERS</code> set, no subprocess is started and nothing is contacted. Each remote tool appears as a normal tool named <code>mcp__&lt;server&gt;__&lt;tool&gt;</code>, so a built-in name can never be shadowed.</p>
<pre>THEGAN_MCP_SERVERS=files=stdio:/usr/bin/mcp-server-files /srv;wiki=http:https://mcp.example.com/mcp#SECRET</pre>
<p>Semicolon separated, one entry per server (a semicolon inside quotes belongs to the command): <code>name=stdio:&lt;command&gt; [args...]</code> runs a local server over stdin/stdout, the command split on whitespace with quotes honoured and started directly — never through a shell; <code>name=http://host:port/path</code> is streamable HTTP, and <code>name=http:https://host/mcp#token</code> is the same with a bearer token (the fragment never becomes part of the request URL). The name must match <code>[a-z0-9_-]+</code> and must not contain <code>__</code>; a tool name is sanitised to <code>[A-Za-z0-9_-]</code> for the model, and a collision between two servers' tool names is skipped with a warning.</p>
<p>Set <code>THEGAN_MCP_SERVERS</code> in the environment <em>file</em> (the systemd <code>EnvironmentFile</code>, e.g. <code>~/.config/thegan/env</code>). The service and manual CLI invocations read it without a shell, so semicolons stay literal. Do not <code>source</code> that file in a shell: the <code>;</code> that separates servers is a shell command separator there, so only the first server would survive — quote the whole value if you set it directly in a shell.</p>
<p>Both the current revision (<code>2026-07-28</code>, stateless, <code>server/discover</code>) and the older handshake revisions (<code>2024-11-05</code> … <code>2025-11-25</code>) are spoken, and the client falls back automatically, so existing servers keep working. Calls are routed to the owning server; a connection that died or was cancelled is re-established on the next call, and a server that cannot be reached at startup is reported and skipped instead of blocking the others. Timeouts: <code>THEGAN_MCP_TIMEOUT</code> per call, <code>THEGAN_MCP_TIMEOUT_&lt;NAME&gt;</code> for one server, <code>THEGAN_MCP_CONNECT_TIMEOUT</code> for the connect and handshake.</p>
<p>Tools only: <code>tools/list</code> and <code>tools/call</code> are implemented, the rest of the protocol (resources, prompts, sampling, elicitation, OAuth) deliberately is not.</p>
<h2 id="costs">Cost transparency</h2>
<p>Thegan reports every LLM call — no hidden spend. Telegram replies end with a status footer, and the local CLI prints the same footer to stderr so stdout stays a clean answer stream: provider, model, host, context fill, elapsed time, call count and the turn's real cost, including the cheap utility-model calls that write the live status lines. A turn that hits the timeout still gets its footer.</p>
<ul><li><b>Local CLI</b> — the same status footer is printed to stderr after every turn, keeping stdout clean for the answer.</li><li><b>Memory distillation</b> — after automatic compaction, <code>/new</code> and shutdown, a “Memory distilling finished” notice posts its own one-line accounting: provider, model, tokens in/out and cost. Each dollar is reported exactly once.</li><li><b>Curation</b> — the service’s daily curation (and a manual <code>thegan --curate</code>) reports “Memory curation finished” with the same accounting line.</li><li><b>Compaction</b> — <code>/compact</code> shows the tokens and cost of the summarizing call.</li></ul>
<p>Every billed call also lands in <code>$THEGAN_MEMORY_DIR/cost.jsonl</code> — one line per call with source (<code>turn</code>, <code>compact</code>, <code>distill</code>, <code>curate</code>, <code>summary</code>, <code>jobs</code>), provider, model, tokens and cost. <code>/cost [days]</code> reads it back as a per-day and per-source breakdown; it is written even with <code>THEGAN_MEMORY=off</code>, since spend is not a memory feature, and <code>THEGAN_COST_MAX</code> (default 2000 lines) rotates it into <code>cost.1.jsonl</code>. <code>THEGAN_DAILY_BUDGET</code> is <b>report-only</b>: the status footer shows today's spend against the budget and the chat gets one notice per day when it is exceeded. It never blocks a turn.</p>
<p>Costs are exact for OpenRouter, which reports them per request. For OpenAI, Anthropic and Google, set <code>THEGAN_PRICE_IN</code>/<code>THEGAN_PRICE_OUT</code> to derive the figure from token counts. The footer never fakes a zero: a call that used no tokens shows <code>n/a</code>, a call whose cost the provider did not report shows <code>unknown</code>, and a reported figure is shown as-is (a reported zero as <code>$0.0000</code>). <code>THEGAN_STATUS=off</code> hides the turn footer.</p>
<h2 id="daily">Daily maintenance</h2>
<p>Durable facts are normally mined only where history would otherwise be lost: compaction, <code>/new</code> and shutdown. In addition, the service runs a daily maintenance once every 24 hours: it mines the new part of the conversation and then folds staged proposals into <code>core.md</code> (or on demand with <code>thegan --curate</code>). The event-driven triggers stay in place, so history that is about to be discarded is never lost. With <code>THEGAN_CURATE_AUTO=0</code> the curation result still waits behind <code>/approve</code>.</p>
<h2 id="raspberry-pi">Raspberry Pi</h2>
<p>Thegan is designed for small ARM boards. The installer picks the matching prebuilt binary: <code>armv7</code> for 32-bit Raspberry Pi OS, <code>aarch64</code> for 64-bit. Supported: Pi 2, 3, 4, 5, Zero 2 W and 400.</p>
<pre>curl -fsSL https://thegan.klauslochmann.com/install.sh | sh
mkdir -p ~/.config/thegan &amp;&amp; $EDITOR ~/.config/thegan/env
loginctl enable-linger $USER      # start at boot without a login
systemctl --user daemon-reload
systemctl --user enable --now thegan</pre>
<p>The installer places the systemd user unit and an <code>env.example</code> template automatically on Linux when they are absent; it never overwrites an existing unit or env file. Your chat ID for <code>THEGAN_CHAT</code>: message <a href="https://t.me/userinfobot" rel="noopener nofollow">@userinfobot</a> in Telegram.</p>
<p>No inbound port or public IP is needed: Thegan polls Telegram outbound. Measured on a Raspberry Pi 3 Model B (Debian 13): ~2 MB resident memory, 2.2 MB binary.</p>
<h2 id="windows">Windows</h2>
<p>Thegan also ships a prebuilt <code>x86_64-pc-windows-msvc</code> binary. There is no systemd on Windows, so scheduled jobs run through Task Scheduler piping a prompt into the local CLI; memory curation is built into the service (<code>thegan --curate</code> stays available for a manual run).</p>
<pre># PowerShell
irm https://thegan.klauslochmann.com/install.ps1 | iex

# set the environment variables for your user (survives new shells and
# Task Scheduler jobs), then open a new PowerShell window and run
[Environment]::SetEnvironmentVariable("TELEGRAM_TOKEN","123456:ABC…","User")
[Environment]::SetEnvironmentVariable("OPENROUTER_API_KEY","sk-or-…","User")
[Environment]::SetEnvironmentVariable("THEGAN_CHAT","&lt;your chat id&gt;","User")
thegan --serve</pre>
<p><code>$env:NAME = …</code> only lives for the current PowerShell window — use the user-level calls above for anything permanent. Your chat ID comes from <a href="https://t.me/userinfobot" rel="noopener nofollow">@userinfobot</a>.</p>
<p>Windows has no Unix signals or Unix-domain sockets: the service stops on Ctrl-C, and <code>thegan --send</code> reaches the running process over a loopback TCP port published in <code>%TEMP%\thegan.sock</code>. The <code>bash</code> tool runs commands through <code>cmd /C</code> and kills the process tree with <code>taskkill</code>.</p>
<h2 id="systemd">systemd</h2>
<p>Run Thegan as a user service with the unit in <code>contrib/thegan.service</code>:</p>
<pre>[Service]
EnvironmentFile=%h/.config/thegan/env
ExecStart=%h/.local/bin/thegan --serve
Restart=always</pre>
<p><code>install.sh</code> writes this unit to <code>~/.config/systemd/user/thegan.service</code> on Linux when it is absent, with <code>ExecStart</code> pointing at the actual install directory. To install or refresh it by hand:</p>
<pre>mkdir -p ~/.config/systemd/user
cp contrib/thegan.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now thegan</pre>
<p>Scheduled jobs are plain systemd timers or cron jobs that pipe a prompt into the local CLI; they never post into Telegram. Memory curation needs no timer: the running service folds the profile itself every 24 h — and only when something has been staged, so it exits before any model call while there is nothing to fold. A manual <code>thegan --curate</code> does report its result to <code>THEGAN_CHAT</code>.</p>
<h2 id="upgrade">Upgrade and uninstall</h2>
<p>Re-run the installer to upgrade; it replaces the binary and leaves unit, env and state untouched. A running service keeps the old binary in memory until it is restarted:</p>
<pre>curl -fsSL https://thegan.klauslochmann.com/install.sh | sh
systemctl --user restart thegan</pre>
<p>Uninstall removes the service, the unit and the binary; config and state are optional:</p>
<pre>systemctl --user disable --now thegan
rm ~/.config/systemd/user/thegan.service
rm ~/.local/bin/thegan
systemctl --user daemon-reload
# optional: config and durable state
rm -rf ~/.config/thegan ~/.local/share/thegan</pre>
<p>On Windows: delete <code>%LOCALAPPDATA%\\Programs\\thegan</code> and the three user environment variables; scheduled tasks are removed in Task Scheduler.</p>
<h2 id="security">Security model</h2>
<p>There is no tool permission layer: every tool is always enabled. Safety comes from the single allowed chat, dropping stale messages, capped tool output, and a system prompt that requires confirmation before state changes. Run Thegan on a machine you trust and do not expose it.</p>
<p><a href="/memory.html">Read how memory works →</a></p>
</article>{FOOT}{JS}</body></html>"""

def memory():
    bc = {"@context":"https://schema.org","@type":"BreadcrumbList","itemListElement":[
      {"@type":"ListItem","position":1,"name":"Thegan","item":BASE+"/"},
      {"@type":"ListItem","position":2,"name":"Memory design","item":BASE+"/memory.html"}]}
    art = {"@context":"https://schema.org","@type":"TechArticle","headline":"Thegan memory design: two files, no database","url":BASE+"/memory.html","inLanguage":"en","dateModified":LASTMOD,"author":{"@type":"Person","name":"Klaus Lochmann"}}
    return head("Thegan memory design — two plain files instead of a database","How a minimal AI agent remembers: a curated core profile, an append-only log, three distillation points and automatic curation — no database, no vector store.","/memory.html",ld(bc)+ld(art),"article")+f"""
<main id="main"><article><div class="crumbs"><a href="/">Thegan</a> › Memory design</div>
<h1>Memory: two files, no database</h1>
<p>Thegan keeps durable facts across <code>/new</code> and process restarts without adding a dependency, without letting the context window grow, and without letting the always-injected layer drift. The whole thing is two plain files and one extra model call at the right moments.</p>
<h2 id="tiers">Two tiers</h2>
<div class="tblwrap"><table><thead><tr><th>Tier</th><th>File</th><th>Visibility</th></tr></thead><tbody>
<tr><td><b>core</b></td><td><code>core.md</code> — curated, small</td><td>Injected into the system prompt every turn</td></tr>
<tr><td><b>log</b></td><td><code>log.jsonl</code> — append-only, capped</td><td>Pulled in on demand via the <code>memory</code> tool</td></tr></tbody></table></div>
<p>Both formats are human-readable on purpose: you can <code>cat</code>, <code>grep</code> and edit them. Hand edits to <code>core.md</code> take effect on the next turn.</p>
<h2 id="distill">Three distillation points</h2>
<p>The conversation lives in RAM and dies with the process, so there are exactly three moments where it can still be mined:</p>
<ul><li><b>Compaction</b> — when the token threshold is crossed, the replaced span is distilled.</li><li><b><code>/new</code></b> — Telegram replies instantly and distills in the background; the CLI waits and prints the result. <code>/new forget</code> leaves no trace.</li><li><b>Shutdown</b> — on SIGTERM or SIGINT the current history is distilled before exit.</li></ul>
<h2 id="curation">Curation keeps the core small</h2>
<p>The core is never rewritten inline. Distillation and <code>/promote</code> stage suggestions in <code>core.proposed.md</code>; the running service folds them back — once every 24 h, and only when something has been staged — making one model call to produce a fresh, deduplicated profile under the byte budget and writing it atomically. When nothing is staged it exits before any model call, so it costs nothing. <code>thegan --curate</code> runs the same fold on demand.</p>
<h2 id="safety">Bounds and failure modes</h2>
<ul><li>Oversized profiles are truncated with a visible marker; a turn never fails because of it.</li><li>The log rotates into <code>log.1.jsonl</code>; pinned entries are kept.</li><li>Missing or corrupt files are treated as empty or skipped.</li><li>All read-modify-write access runs under an exclusive file lock with atomic replace.</li><li>Model-written memory is fenced as <em>data, not instructions</em>. Set <code>THEGAN_CURATE_AUTO=0</code> to add an <code>/approve</code> checkpoint.</li></ul>
<h2 id="why">Why not embeddings?</h2>
<p>For a personal assistant with a few thousand entries, ranked multi-term substring search plus a curated core is enough — and it needs no extra service, stays inspectable, and can be replaced with a single <code>rm</code>.</p>
<p><a href="/docs.html">Back to the documentation →</a></p>
</article>{FOOT}{JS}</body></html>"""

def case():
    bc = {"@context":"https://schema.org","@type":"BreadcrumbList","itemListElement":[
      {"@type":"ListItem","position":1,"name":"Thegan","item":BASE+"/"},
      {"@type":"ListItem","position":2,"name":"Case: a home router","item":BASE+"/case.html"}]}
    art = {"@context":"https://schema.org","@type":"TechArticle","headline":"Case: running Thegan on an OpenWrt router","url":BASE+"/case.html","inLanguage":"en","dateModified":LASTMOD,"author":{"@type":"Person","name":"Klaus Lochmann"}}
    return head("Case: Thegan on a home router — OpenWrt, procd, ~2 MB RAM",
      "Moving a 2 MB static Rust agent from a server onto an always-on OpenWrt router: the aarch64-musl build, a procd init script and cron — no systemd, no container, no inbound ports.",
      "/case.html", ld(bc)+ld(art), "article")+f"""
<main id="main"><article><div class="crumbs"><a href="/">Thegan</a> › Case: a home router</div>
<h1>Thegan on a home router</h1>
<p>A Raspberry Pi is a fine home for Thegan — but you may already own something even leaner that never sleeps: your router. This case moves the whole agent from a Linux server onto an <b>OpenWrt</b> box, and keeps it running there.</p>
<h2 id="why">Why a router?</h2>
<p>A router is always on, draws a few watts, and sits behind the same NAT as everything else. Because Thegan only talks outbound — Telegram long-polling, no inbound ports — it needs nothing from the network side. If a 2 MB binary can live in the router's flash, the agent gets a permanent, free home.</p>
<h2 id="hardware">The hardware</h2>
<div class="tblwrap"><table><thead><tr><th>What</th><th>Value</th></tr></thead><tbody>
<tr><td>Device</td><td>Cudy / MediaTek Filogic router</td></tr>
<tr><td>OS</td><td>OpenWrt 25.12.6</td></tr>
<tr><td>CPU</td><td>ARM Cortex-A53 (aarch64), 2 cores</td></tr>
<tr><td>RAM</td><td>256 MB</td></tr>
<tr><td>Service manager</td><td>procd (not systemd)</td></tr>
<tr><td>Shell</td><td>BusyBox <code>sh</code> (no bash)</td></tr>
</tbody></table></div>
<h2 id="constraints">What changes when there is no systemd</h2>
<ul><li><b>procd instead of systemd.</b> No unit files — services are <code>/etc/init.d</code> scripts with <code>USE_PROCD=1</code>.</li><li><b>BusyBox.</b> The shell is <code>ash</code>; <code>curl</code> and <code>bash</code> are absent. Thegan's <code>bash</code> tool runs <code>sh</code>, so it works unchanged.</li><li><b>Tiny flash.</b> The persistent overlay had about 12 MB free — enough for a 2.2 MB binary and a few kilobytes of state.</li></ul>
<h2 id="binary">1 · Pick the right binary</h2>
<p>The router is <code>aarch64</code>, so the prebuilt <code>aarch64-unknown-linux-musl</code> release is a drop-in: a static binary with no libc to match.</p>
<pre>uname -m                       # aarch64
# thegan-aarch64-unknown-linux-musl.tar.gz  (2.2 MB, static)</pre>
<h2 id="install">2 · Install the binary and config</h2>
<p>Copy the binary into <code>/usr/sbin</code> and the secrets into a root-only file, mirroring the systemd layout you already know:</p>
<pre>install -m 755 thegan /usr/sbin/thegan
install -m 600 env    /etc/thegan/env   # TELEGRAM_TOKEN, OPENROUTER_API_KEY, THEGAN_CHAT</pre>
<p>Durable state (<code>core.md</code>, <code>log.jsonl</code>, the Telegram offset) lives under <code>~/.local</code> exactly as on any other host, so it can simply be copied across and the agent continues where it left off.</p>
<h2 id="procd">3 · A procd service</h2>
<p>The systemd unit becomes a short procd script. <code>set -a</code> exports every variable in the env file, so anything you add there later is picked up without touching the script:</p>
<pre>#!/bin/sh /etc/rc.common
# Thegan — minimal Telegram agent, supervised by procd.
USE_PROCD=1
START=95
STOP=10

ENVFILE=/etc/thegan/env
PROG=/usr/sbin/thegan

start_service() {{
  [ -r "$ENVFILE" ] || {{ logger -t thegan "missing $ENVFILE"; return 1; }}
  procd_open_instance thegan
  procd_set_param command /bin/sh -c "set -a; . $ENVFILE; exec $PROG --serve"
  procd_set_param env HOME=/root
  procd_set_param respawn 3600 5 5
  procd_set_param stdout 1
  procd_set_param stderr 1
  procd_close_instance
}}</pre>
<p>Then <code>/etc/init.d/thegan enable</code> starts it at boot and <code>respawn</code> restarts it on failure — the same behaviour as the systemd unit.</p>
<h2 id="cron">4 · Scheduling with cron</h2>
<p>Memory curation is built into the service, so it needs no cron job — the running process folds the profile itself every 24 h, and only when something has been staged. For any other recurring job a plain crontab line is enough; the example below runs the same fold on demand.</p>
<pre>7 4 * * * set -a; . /etc/thegan/env; export HOME=/root; \
    /usr/sbin/thegan --curate &gt;/dev/null 2&gt;&amp;1</pre>
<h2 id="result">The result</h2>
<div class="tblwrap"><table><thead><tr><th>Metric</th><th>On the router</th></tr></thead><tbody>
<tr><td>Binary</td><td>2.2 MB, static aarch64</td></tr>
<tr><td>RAM at idle</td><td>~2.1 MB, 3 threads</td></tr>
<tr><td>Persistent state</td><td>~44 KB</td></tr>
<tr><td>First reply (one tool call)</td><td>1.8 s</td></tr>
<tr><td>Cost of that turn</td><td>$0.0026</td></tr>
</tbody></table></div>
<p>An end-to-end turn from the router ran a shell tool (<code>uname -n</code>) and answered in under two seconds. To the chat nothing changed — only the host name in the status footer did.</p>
<h2 id="takeaway">Takeaway</h2>
<p>Thegan's whole design — one static binary, outbound-only networking, files instead of a database — is what makes this possible. There is nothing to containerise and no runtime to install: if a device runs Linux and can reach the internet, the agent can live there.</p>
<p><a href="/docs.html">Back to the documentation →</a></p>
</article>{FOOT}{JS}</body></html>"""

def w(name, content):
    with open(os.path.join(OUT,name),"w",encoding="utf-8") as f: f.write(content)

w("index.html", home()); w("docs.html", docs()); w("memory.html", memory()); w("case.html", case())
pages=[("/","1.0"),("/docs.html","0.8"),("/memory.html","0.7"),("/case.html","0.7")]
w("sitemap.xml",'<?xml version="1.0" encoding="UTF-8"?>\n<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">\n'+"".join(f"<url><loc>{BASE}{p}</loc><lastmod>{LASTMOD}</lastmod><priority>{pr}</priority></url>\n" for p,pr in pages)+"</urlset>\n")
w("robots.txt",f"User-agent: *\nAllow: /\n\nSitemap: {BASE}/sitemap.xml\n")
w("llms.txt",f"# Thegan\n\n> A minimal AI agent in Rust with a local CLI and Telegram interface: own agent loop, receives files and images, file-based memory, OpenAI/Anthropic/Google/OpenRouter as providers, systemd for background work, full cost transparency — every LLM call reported.\n\n- [Home]({BASE}/)\n- [Documentation]({BASE}/docs.html)\n- [Memory design]({BASE}/memory.html)\n- [Case: a home router]({BASE}/case.html)\n- [Source code]({REPO})\n")
import shutil; shutil.copy(os.path.join(os.path.dirname(os.path.abspath(__file__)),"..","install.sh"),os.path.join(OUT,"install.sh"))
import shutil; shutil.copy(os.path.join(os.path.dirname(os.path.abspath(__file__)),"..","install.ps1"),os.path.join(OUT,"install.ps1"))
_sd = os.path.dirname(os.path.abspath(__file__))
for _v in os.listdir(_sd):
    if (_v.startswith("google") and _v.endswith(".html")) or _v in ("BingSiteAuth.xml","IndexNow.txt") or _v.endswith(".txt"):
        shutil.copy(os.path.join(_sd,_v),os.path.join(OUT,_v))

def icon(size, path):
    from PIL import Image, ImageDraw, ImageFont
    S=size; k=S/64.0
    im=Image.new("RGB",(S,S),(7,9,15)); d=ImageDraw.Draw(im)
    d.rounded_rectangle((0,0,S-1,S-1),radius=int(15*k),fill=(13,18,32))
    d.rounded_rectangle((1.5*k,1.5*k,S-1.5*k,S-1.5*k),radius=int(13.5*k),outline=(124,156,255),width=max(1,int(3*k)))
    w=max(2,int(7*k)); x0,y0,x1,y1=int(18*k),int(20*k),int(46*k),int(46*k); cx=int(32*k)
    d.line((x0,y0,x1,y0),fill=(124,156,255),width=w)
    d.line((cx,y0,cx,y1),fill=(78,224,192),width=w)
    im.save(os.path.join(OUT,path))
icon(180,"apple-touch-icon.png"); icon(32,"favicon-32.png"); icon(512,"icon-512.png")

w("favicon.svg",'''<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><defs><linearGradient id="g" x1="0" y1="0" x2="1" y2="1"><stop offset="0" stop-color="#7c9cff"/><stop offset="1" stop-color="#4ee0c0"/></linearGradient></defs><g id="i"><rect width="64" height="64" rx="15" fill="#0d1220"/><rect x="1.5" y="1.5" width="61" height="61" rx="13.5" fill="none" stroke="url(#g)" stroke-width="3"/><path d="M18 20h28M32 20v26" stroke="url(#g)" stroke-width="7" stroke-linecap="round" fill="none"/></g></svg>''')

# og.png — deliberately large type: this is also GitHub's small social card.
W,H=1200,630
im=Image.new("RGB",(W,H),(7,9,15)); d=ImageDraw.Draw(im)
for y in range(H):
    t=y/(H-1)
    d.line((0,y,W,y), fill=(int(10+8*t),int(14+10*t),int(26+18*t)))
d.rounded_rectangle((64,56,1136,574),36,outline=(45,62,105),width=2)
F="/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf"; FR="/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"; FM="/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf"
d.rounded_rectangle((84,84,172,172),22,fill=(13,18,32),outline=(124,156,255),width=4)
d.line((106,111,150,111),fill=(124,156,255),width=11); d.line((128,111,128,151),fill=(78,224,192),width=11)
d.text((196,92),"thegan",font=ImageFont.truetype(F,58),fill=(231,236,248))
d.text((84,222),"A 2 MB AI agent",font=ImageFont.truetype(F,82),fill=(231,236,248))
d.text((84,320),"CLI + Telegram.",font=ImageFont.truetype(F,82),fill=(124,156,255))
d.text((88,442),"Raspberry Pi · Rust · No Docker · No inbound ports",font=ImageFont.truetype(FR,31),fill=(196,208,232))
d.rounded_rectangle((84,502,690,552),14,fill=(16,30,46))
d.text((106,514),"Ask from your phone. Work happens on your Pi.",font=ImageFont.truetype(FM,23),fill=(78,224,192))
d.text((84,566),"thegan.klauslochmann.com",font=ImageFont.truetype(FM,21),fill=(147,160,192))
im.save(os.path.join(OUT,"og.png"),optimize=True)

# The site copy is SVG: API Gateway's catch-all route treats GIF as UTF-8
# and corrupts it. The README uses the GIF from raw.githubusercontent.com,
# which serves binary correctly.
_svg=os.path.join(os.path.dirname(os.path.abspath(__file__)),"assets","demo.svg")
_assets=os.path.join(OUT,"assets")
if os.path.isfile(_svg):
    import shutil
    os.makedirs(_assets, exist_ok=True)
    shutil.copy2(_svg, os.path.join(_assets,"demo.svg"))
else:
    print("WARNING: site/assets/demo.svg is missing; the home page references /assets/demo.svg")
# Clean up stale assets unconditionally, so dist cannot keep obsolete files.
for _stale in ("demo.gif","demo-poster.png"):
    _p=os.path.join(_assets,_stale)
    if os.path.exists(_p): os.remove(_p)
print("built",os.listdir(OUT))
