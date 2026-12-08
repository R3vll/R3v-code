//! `summarize` tool: fetch a web page, a YouTube video, or a GitHub
//! repository and hand the model clean, chunked text to summarize.
//!
//! The tool does NOT write the summary itself — there is no local model to
//! do it with. Its job is retrieval and preparation: fetch the source,
//! strip it down to readable text, split it into chunks that fit the
//! context budget, and return it with enough metadata (title, source URL,
//! content type, language) for the agent to write the summary.
//!
//! Three sources:
//!
//! * Web pages — fetched with the same transport shape as `webfetch`
//!   (a `reqwest` client with automatic redirects disabled, redirects
//!   followed by hand with the SSRF guard re-run on every hop), then
//!   turned into plain text with `webfetch::html_to_text`, which drops
//!   `<script>`, `<style>`, `<nav>`, `<aside>` and form controls.
//!   Non-HTML text payloads pass through as-is; binary payloads
//!   (e.g. PDF) are refused with an honest explanation.
//! * YouTube videos — the transcript comes from YouTube's own caption
//!   endpoint, `https://www.youtube.com/api/timedtext`, no API key and no
//!   login: `?v=<id>&type=list` lists the caption tracks, then
//!   `?v=<id>&lang=<code>&fmt=json3` returns the timed transcript as
//!   JSON. Title/author come from the oEmbed endpoint
//!   (`https://www.youtube.com/oembed?url=…&format=json`). The caption
//!   search is exhaustive before the tool gives up on a transcript:
//!   every track the list endpoint returns is tried in preference order
//!   (requested language, then English, then any manual track, then any
//!   auto-generated track in any language), and the watch page's
//!   `ytInitialPlayerResponse` is also read, because its
//!   `captionTracks` list includes auto-generated tracks the list
//!   endpoint omits. When there are still no captions, the fallback
//!   chain is: (1) the Invidious public instance's captions endpoint
//!   (no key, best effort — public instances are flaky); (2) WayinVideo
//!   — the WayinVideo API transcribes the video's audio itself, so it
//!   needs no captions, but only when `WAYIN_API_KEY` is set in the
//!   environment, and it consumes Wayin API Units (1 per minute of
//!   video, rounded up, per Wayin's pricing page — see the README);
//!   (3) audio transcription — `yt-dlp` downloads the audio-only stream
//!   and the OpenAI Whisper API transcribes it, but only when `yt-dlp` is
//!   installed and `OPENAI_API_KEY` is set in the environment, and the
//!   audio is sent to OpenAI only in that case; (4) the video's
//!   chapters (from the player response) plus its description, clearly
//!   labelled as such and never presented as a transcript. When even
//!   that cannot be read (age-restricted, private, removed, or YouTube
//!   blocking the request) it reports the failure and the HTTP status
//!   instead of inventing content. WayinVideo is also the primary
//!   transcription path for short-form video links the caption steps
//!   cannot handle at all — Instagram/Facebook reels, TikTok, Vimeo,
//!   Dailymotion, Kick, Twitch and Rumble URLs go straight to Wayin
//!   when `WAYIN_API_KEY` is set, and are reported honestly when it
//!   is not. No API key value is ever stored, logged, or written into
//!   this file: `WAYIN_API_KEY` and `OPENAI_API_KEY` are read from the
//!   environment at runtime only.
//! * GitHub repositories — the public GitHub API
//!   (`https://api.github.com/repos/<owner>/<repo>`), no token: repo
//!   metadata, language breakdown, the recursive file tree (capped,
//!   vendored/generated directories skipped), the root README in full,
//!   and a smart sample of key files (manifests, entry points, CI
//!   workflows) with per-file and total size caps. A `/tree/<branch>/<path>`
//!   URL summarizes that directory; a `/blob/<branch>/<path>` URL returns
//!   that single file. The branch in the URL is honoured, otherwise the
//!   repo's default branch is used. Private or missing repos answer 404
//!   and are reported as "private or missing" without guessing; an
//!   exhausted API rate limit (60 unauthenticated requests/hour) is
//!   reported with the reset time instead of failing silently. Whole
//!   repos are never dumped — everything is capped so the output stays
//!   under the registry's 30,000-character tool-output cap.
//! * GitHub gists — the public Gist API (`https://api.github.com/gists/<id>`),
//!   no token: the gist's description, owner and file list, and each
//!   file's content (inline `content` from the API response when complete,
//!   otherwise the file's `raw_url` on gist.githubusercontent.com).
//!   A `/<revision>` path segment pins one revision, and a `#file-<slug>`
//!   anchor returns just that one file. Private or missing gists answer
//!   404 and are reported as "private or missing" without guessing; an
//!   exhausted API rate limit is reported with the reset time. Binary and
//!   oversize files are refused with the reason stated, and files are
//!   included in order until the detail budget runs out, with a note
//!   about what was left out.
//!
//! Honesty rules: a missing transcript is reported as missing, never
//! papered over with a description presented as a transcript; a fetch
//! failure reports its status code; output always says which source the
//! text actually came from (`transcript`, `transcribed-audio`,
//! `wayin-transcript`, `wayin-summary`, `chapters+description`,
//! `description-only`, `page-text`, `github-api`). A Wayin summary is
//! never presented as a transcript, and a transcript is never presented
//! as a Wayin summary.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, bail};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Tool, ToolContext, ToolExecutionClass, ToolOutput};

/// Upper bound on a single fetched body (page HTML, watch page, captions).
const MAX_BODY_BYTES: usize = 5 * 1024 * 1024; // 5MB, same as webfetch
/// Redirect hops followed by hand, each one re-checked against the SSRF guard.
const MAX_REDIRECTS: usize = 5;
/// Characters per chunk handed to the model.
const CHUNK_CHARS: usize = 4_000;
/// Per-request network timeout.
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Base URL for the public GitHub API. No token is sent: public repos are
/// readable unauthenticated, at 60 requests/hour per IP (shared with
/// everything else on the machine/network).
const GITHUB_API: &str = "https://api.github.com";
/// Public Invidious instance used as a best-effort alternate source for
/// YouTube captions when YouTube's own endpoints return nothing. No key.
/// Public instances are flaky (they 403 or go down), so a failure here
/// is never fatal — the chain just moves on. Verified only as far as the
/// documented shape (`GET /api/v1/captions/<id>` lists tracks as JSON,
/// `?lang=<code>` returns WebVTT); a live check of this instance
/// returned 403, so treat it as unverified until a live test succeeds.
const INVIDIOUS_INSTANCE: &str = "https://inv.nadeko.net";
/// OpenAI audio-transcriptions endpoint (Whisper). Only called when the
/// user has `OPENAI_API_KEY` set in the environment and `yt-dlp` is
/// installed — the audio leaves the machine for OpenAI only in that
/// case. reqwest here has no `multipart` feature, so the multipart body
/// is built by hand (see `build_whisper_multipart`).
const WHISPER_API_URL: &str = "https://api.openai.com/v1/audio/transcriptions";
/// WayinVideo API base URL (v2). Docs: https://wayin.ai/api-docs/
/// (Introduction, Video Transcription API, Video Summarization API).
/// Auth: `Authorization: Bearer <key>` plus
/// `x-wayinvideo-api-version: v2`. The key is read from the
/// `WAYIN_API_KEY` environment variable at runtime only — it is never
/// stored, logged, or written into this file. Submit a task
/// (`POST /transcripts` or `POST /summaries` with `{"video_url": …}`),
/// then poll `GET /transcripts/results/{id}` (or
/// `/summaries/results/{id}`) until `status` is `SUCCEEDED` or
/// `FAILED` (`CREATED → QUEUED → ONGOING → SUCCEEDED / FAILED`).
/// Cost (pricing page, 2026-12-04): 1 API Unit per minute of video,
/// rounded up to whole minutes, for both transcription and
/// summarization. Insufficient units → HTTP 400 with a message saying
/// so; bad/invalid key → HTTP 403; rate/concurrency limit → HTTP 429.
const WAYIN_API_BASE: &str = "https://wayinvideo-api.wayin.ai/api/v2";
/// How long the whole Wayin step (submit + poll) may take. Wayin
/// processes hours-long videos, so this is deliberately long; the
/// caller also wraps it in a timeout.
const WAYIN_TIMEOUT: Duration = Duration::from_secs(600);
/// Seconds between Wayin result polls.
const WAYIN_POLL_INTERVAL: Duration = Duration::from_secs(10);
/// Per-request timeout for a single Wayin submit/poll call.
const WAYIN_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Largest audio file the Whisper API accepts (25 MB).
const MAX_AUDIO_FILE_BYTES: usize = 25 * 1024 * 1024;
/// Largest audio download `yt-dlp` is allowed to fetch (bestaudio only).
const MAX_AUDIO_DOWNLOAD_MB: u64 = 90;
/// How long the audio download may take.
const AUDIO_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(240);
/// How long the whole transcription step (download + upload + transcribe)
/// may take.
const TRANSCRIBE_TIMEOUT: Duration = Duration::from_secs(300);
/// How long a helper-binary probe (`yt-dlp --version`, `ffmpeg -version`)
/// may take.
const HELPER_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// Base URL for raw file contents, used for README and key files.
const GITHUB_RAW: &str = "https://raw.githubusercontent.com";
/// Most tree entries kept after filtering (before the rendered tree is
/// itself capped by character count).
const MAX_TREE_ENTRIES: usize = 500;
/// Largest single file fetched for a repo summary (README or key file).
const MAX_REPO_FILE_BYTES: usize = 100_000;
/// Most key files sampled from a repo or directory.
const MAX_KEY_FILES: usize = 8;
/// Most characters of one key file's content included.
const MAX_KEY_FILE_CHARS: usize = 3_000;
/// Most characters of the rendered file tree included.
const MAX_TREE_CHARS: usize = 4_000;
/// How many branch-name segments to try when resolving a `/tree/` or
/// `/blob/` URL (branch names may contain `/`, e.g. `feature/foo`).
const MAX_BRANCH_SEGMENTS: usize = 3;

/// Directories skipped when listing a repo tree or sampling key files:
/// vendored, generated, build and dependency output — never useful in a
/// summary and usually huge.
const GITHUB_SKIP_DIRS: &[&str] = &[
    "node_modules",
    "target",
    ".git",
    "dist",
    "build",
    "vendor",
    "__pycache__",
    ".venv",
    "venv",
    ".idea",
    ".next",
    "out",
    "bin",
    "obj",
    "coverage",
    ".terraform",
    ".gradle",
    "Pods",
];

/// File extensions that are binary or otherwise not readable text, so they
/// are never fetched as key files or returned as a single file.
const BINARY_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "ico", "bmp", "pdf", "zip", "tar", "gz", "xz", "7z",
    "rar", "exe", "dll", "so", "dylib", "bin", "o", "a", "class", "jar", "war", "wasm", "pyc",
    "woff", "woff2", "ttf", "otf", "eot", "mp3", "mp4", "wav", "mov", "avi", "db", "sqlite",
    "sqlite3", "map",
];

/// How much source text is returned, by requested detail. The tool does not
/// summarize; the budget is how much raw content the model gets to work
/// with. All three stay under the registry's 30,000-character tool-output
/// cap once the header is added.
fn detail_budget(detail: &str) -> Result<usize> {
    match detail {
        "short" => Ok(6_000),
        "medium" => Ok(12_000),
        "detailed" => Ok(25_000),
        other => bail!("unknown detail '{other}': use short, medium or detailed"),
    }
}

#[derive(Deserialize)]
struct SummarizeInput {
    url: String,
    #[serde(default = "default_detail")]
    detail: String,
    /// Preferred caption language code for YouTube videos (e.g. "en", "fr").
    /// Falls back to English, then to any available track.
    #[serde(default)]
    language: Option<String>,
}

fn default_detail() -> String {
    "medium".to_string()
}

/// One caption track from the `timedtext?type=list` response.
#[derive(Debug, Clone)]
struct CaptionTrack {
    lang_code: String,
    name: String,
    /// `true` for auto-generated tracks (`kind="asr"`).
    auto_generated: bool,
}

pub struct SummarizeTool {
    client: reqwest::Client,
}

/// HTTP client for user-supplied fetches, mirroring `webfetch::fetch_client`:
/// redirects are deliberately **not** followed by the transport, because the
/// SSRF guard validates the initial URL only and reqwest's default policy
/// would carry a redirect straight to a private address.
fn fetch_client() -> reqwest::Client {
    use std::sync::OnceLock;
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .user_agent(crate::r3v_code_provider_core::R3V_CODE_USER_AGENT)
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(20))
                .timeout(FETCH_TIMEOUT)
                .build()
                .unwrap_or_else(|err| {
                    crate::logging::warn(&format!("summarize: failed to build HTTP client: {err}"));
                    reqwest::Client::builder()
                        .redirect(reqwest::redirect::Policy::none())
                        .build()
                        .expect("summarize requires a client with automatic redirects disabled")
                })
        })
        .clone()
}

impl SummarizeTool {
    pub fn new() -> Self {
        Self {
            client: fetch_client(),
        }
    }
}

/// What a single GET returned, after redirects were followed by hand.
struct Fetched {
    url: String,
    status: reqwest::StatusCode,
    content_type: String,
    body: String,
}

/// Run webfetch's SSRF guard (public hosts only) on `url`. It does blocking
/// DNS, so it runs on a blocking thread.
async fn guard_url(url: &str) -> Result<String> {
    let url = url.to_string();
    tokio::task::spawn_blocking(move || super::webfetch::guard_target_blocking(&url))
        .await
        .context("summarize: SSRF guard task failed")?
}

/// GET `url`, following up to `MAX_REDIRECTS` redirects by hand, re-running
/// the SSRF guard on every hop. Returns the final response even on a
/// non-2xx status so the caller can report the status honestly.
async fn fetch_url(client: &reqwest::Client, url: &str) -> Result<Fetched> {
    let mut current = guard_url(url).await?;
    for _ in 0..=MAX_REDIRECTS {
        let response = client
            .get(&current)
            .send()
            .await
            .with_context(|| format!("summarize: request to {current} failed"))?;
        let status = response.status();
        if matches!(
            status,
            reqwest::StatusCode::MOVED_PERMANENTLY
                | reqwest::StatusCode::FOUND
                | reqwest::StatusCode::SEE_OTHER
                | reqwest::StatusCode::TEMPORARY_REDIRECT
                | reqwest::StatusCode::PERMANENT_REDIRECT
        ) {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
                .ok_or_else(|| anyhow::anyhow!("redirect from {current} had no Location"))?;
            let base = url::Url::parse(&current).context("summarize: bad redirect base URL")?;
            let next = base
                .join(&location)
                .context("summarize: bad redirect target")?
                .to_string();
            current = guard_url(&next).await?;
            continue;
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();
        let bytes = response.bytes().await?;
        if bytes.len() > MAX_BODY_BYTES {
            bail!("response from {current} is larger than 5MB; refusing to fetch it");
        }
        return Ok(Fetched {
            url: current,
            status,
            content_type,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        });
    }
    bail!("too many redirects fetching {url}")
}

/// Extract a YouTube video id from a watch, Shorts, embed, live, `v/` or
/// `youtu.be` URL. Returns `None` for anything that is not a YouTube video
/// URL, so other video sites fall through to the plain page path.
fn extract_video_id(raw_url: &str) -> Option<String> {
    let parsed = url::Url::parse(raw_url.trim()).ok()?;
    let host = parsed
        .host_str()?
        .trim_start_matches("www.")
        .to_ascii_lowercase();
    if host == "youtu.be" {
        let id = parsed
            .path_segments()?
            .next()
            .filter(|segment| !segment.is_empty())?;
        return Some(id.to_string());
    }
    if host != "youtube.com" && host != "m.youtube.com" && host != "music.youtube.com" {
        return None;
    }
    if let Some(id) = parsed
        .query_pairs()
        .find(|(key, _)| key == "v")
        .map(|(_, value)| value.into_owned())
        .filter(|id| !id.is_empty())
    {
        return Some(id);
    }
    let mut segments = parsed.path_segments()?;
    match segments.next()? {
        "shorts" | "embed" | "live" | "v" => segments
            .next()
            .filter(|segment| !segment.is_empty())
            .map(str::to_string),
        _ => None,
    }
}

/// What a GitHub URL points at: the whole repo, one directory, or one file.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GithubTargetKind {
    Repo,
    Dir,
    File,
}

#[derive(Debug, Clone)]
struct GithubTarget {
    owner: String,
    repo: String,
    kind: GithubTargetKind,
    /// Path segments after `/tree/` or `/blob/` (branch + path, unresolved).
    rest: Vec<String>,
}

/// Parse a `github.com/<owner>/<repo>` URL. Returns `None` for anything
/// that is not a repo/tree/blob URL — issue, PR, release, settings and
/// other GitHub pages fall through to the plain page path, which reads
/// them as web pages. A trailing `.git` on the repo name is stripped.
fn parse_github_url(raw_url: &str) -> Option<GithubTarget> {
    let parsed = url::Url::parse(raw_url.trim()).ok()?;
    let host = parsed
        .host_str()?
        .trim_start_matches("www.")
        .to_ascii_lowercase();
    if host != "github.com" {
        return None;
    }
    let segments: Vec<String> = parsed
        .path_segments()?
        .filter(|segment| !segment.is_empty())
        .map(str::to_string)
        .collect();
    if segments.len() < 2 {
        return None;
    }
    let owner = segments[0].clone();
    let repo = segments[1].trim_end_matches(".git").to_string();
    if owner.is_empty()
        || repo.is_empty()
        || !owner
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
        || !repo
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return None;
    }
    let rest = segments[2..].to_vec();
    if rest.is_empty() {
        return Some(GithubTarget {
            owner,
            repo,
            kind: GithubTargetKind::Repo,
            rest: Vec::new(),
        });
    }
    let (kind, rest) = match rest[0].as_str() {
        "tree" => (GithubTargetKind::Dir, rest[1..].to_vec()),
        "blob" => (GithubTargetKind::File, rest[1..].to_vec()),
        _ => return None,
    };
    if rest.is_empty() {
        return None;
    }
    Some(GithubTarget {
        owner,
        repo,
        kind,
        rest,
    })
}

/// What a Gist URL points at: the gist id, an optional revision (a commit
/// SHA from a `/<revision>` path segment), and an optional single-file
/// anchor (`#file-<slug>`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct GistTarget {
    id: String,
    revision: Option<String>,
    /// Slug from a `#file-<slug>` anchor, e.g. `hello-py` for `hello.py`.
    file: Option<String>,
}

/// True when `s` looks like a gist id or a revision SHA: hex characters
/// only. Gist ids are 32 hex characters; older ones are shorter, and
/// revisions may be abbreviated, so accept 5–64 hex characters. Anything
/// else is answered 404 by the API anyway; this only keeps plain words
/// (a user page, a non-hex id) from being treated as a gist at all.
fn is_hex_id(s: &str) -> bool {
    (5..=64).contains(&s.len()) && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// Parse a Gist URL. Accepted forms:
/// `gist.github.com/<user>/<id>`, `gist.github.com/<id>`,
/// `gist.github.com/<user>/<id>/<revision>`, and the API form
/// `api.github.com/gists/<id>` (optionally `/<revision>`). A
/// `#file-<slug>` anchor may be attached to any of them. Returns `None`
/// for anything that is not a gist URL, so it falls through to the plain
/// page path. A trailing `.git` on the id is stripped (clone URLs).
fn parse_gist_url(raw_url: &str) -> Option<GistTarget> {
    let parsed = url::Url::parse(raw_url.trim()).ok()?;
    let host = parsed
        .host_str()?
        .trim_start_matches("www.")
        .to_ascii_lowercase();
    let segments: Vec<String> = parsed
        .path_segments()?
        .filter(|segment| !segment.is_empty())
        .map(str::to_string)
        .collect();
    let file = parsed
        .fragment()
        .and_then(|fragment| fragment.strip_prefix("file-"))
        .filter(|slug| !slug.is_empty())
        .map(str::to_string);
    if host == "api.github.com" {
        // /gists/<id> or /gists/<id>/<revision>
        if segments.first().map(String::as_str) != Some("gists")
            || segments.len() < 2
            || segments.len() > 3
            || !is_hex_id(&segments[1])
        {
            return None;
        }
        let revision = match segments.get(2) {
            Some(revision) if is_hex_id(revision) => Some(revision.clone()),
            Some(_) => return None,
            None => None,
        };
        return Some(GistTarget {
            id: segments[1].clone(),
            revision,
            file,
        });
    }
    if host != "gist.github.com" {
        return None;
    }
    let id = |segment: &str| segment.trim_end_matches(".git").to_string();
    match segments.len() {
        1 => {
            // /<id>
            let id = id(&segments[0]);
            if !is_hex_id(&id) {
                return None;
            }
            Some(GistTarget {
                id,
                revision: None,
                file,
            })
        }
        2 => {
            // /<user>/<id>
            let id = id(&segments[1]);
            if !is_hex_id(&id) {
                return None;
            }
            Some(GistTarget {
                id,
                revision: None,
                file,
            })
        }
        3 => {
            // /<user>/<id>/<revision>
            let id = id(&segments[1]);
            if !is_hex_id(&id) || !is_hex_id(&segments[2]) {
                return None;
            }
            Some(GistTarget {
                id,
                revision: Some(segments[2].clone()),
                file,
            })
        }
        _ => None,
    }
}

/// GitHub's `#file-<slug>` anchor for a gist file: the file name
/// lowercased with every run of non-alphanumeric characters collapsed to
/// a single `-` (e.g. `hello.py` → `hello-py`, `My Notes.md` →
/// `my-notes-md`).
fn gist_file_slug(filename: &str) -> String {
    let mut slug = String::new();
    for c in filename.to_ascii_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    slug
}

/// True when a gist file matches a `#file-<slug>` anchor, either by the
/// slug form or by the plain lowercased file name.
fn gist_file_matches_anchor(filename: &str, slug: &str) -> bool {
    gist_file_slug(filename) == slug || filename.to_ascii_lowercase() == slug
}

/// One file of a gist, from `GET /gists/<id>`.
#[derive(Debug, Clone)]
struct GistFile {
    filename: String,
    language: Option<String>,
    size: u64,
    raw_url: Option<String>,
    /// Full content, present in the single-gist response unless the file
    /// was truncated (`truncated: true`); then `raw_url` must be used.
    content: Option<String>,
    truncated: bool,
}

/// The `files` object of a single-gist API response as a list, sorted by
/// file name — the API object has no guaranteed order, so sorting keeps
/// the output deterministic. Missing fields fall back to safe defaults;
/// a response with no `files` object gives an empty list.
fn parse_gist_files(value: &Value) -> Vec<GistFile> {
    let mut files = Vec::new();
    if let Some(object) = value.get("files").and_then(Value::as_object) {
        for (key, file) in object {
            files.push(GistFile {
                filename: file
                    .get("filename")
                    .and_then(Value::as_str)
                    .unwrap_or(key)
                    .to_string(),
                language: file
                    .get("language")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                size: file.get("size").and_then(Value::as_u64).unwrap_or(0),
                raw_url: file
                    .get("raw_url")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                content: file
                    .get("content")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                truncated: file
                    .get("truncated")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            });
        }
    }
    files.sort_by(|a, b| a.filename.cmp(&b.filename));
    files
}

/// Split the segments after `/tree/` or `/blob/` into (branch, path)
/// candidates, longest branch first: a branch name may itself contain
/// `/` (e.g. `feature/foo`), so `feature/foo/src` could be branch
/// `feature/foo` + path `src` or branch `feature` + path `foo/src`. The
/// caller tries each candidate against the API until one answers 200.
fn split_branch_candidates(segments: &[String]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let max = segments.len().min(MAX_BRANCH_SEGMENTS);
    for take in (1..=max).rev() {
        out.push((segments[..take].join("/"), segments[take..].join("/")));
    }
    out
}

/// Percent-encode one URL path segment (or a whole `/`-separated path,
/// keeping the separators). Spaces and other unsafe bytes become `%XX`;
/// the API and raw hosts both accept this form.
fn encode_path(path: &str) -> String {
    let mut out = String::new();
    for byte in path.as_bytes() {
        let byte = *byte;
        if byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// What one GitHub API GET returned, with the rate-limit headers kept so
/// the caller can tell an exhausted bucket apart from a real failure.
struct ApiResponse {
    status: reqwest::StatusCode,
    body: String,
    rate_remaining: Option<u64>,
    rate_reset: Option<u64>,
}

/// GET a GitHub API URL: one guarded request, no redirect following (the
/// API does not redirect these endpoints), with the API accept header.
/// The body is capped at `MAX_BODY_BYTES` like any other fetch.
async fn fetch_api(client: &reqwest::Client, url: &str) -> Result<ApiResponse> {
    let guarded = guard_url(url).await?;
    let response = client
        .get(&guarded)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .await
        .with_context(|| format!("summarize: GitHub API request to {guarded} failed"))?;
    let status = response.status();
    let header_num = |name: &str| -> Option<u64> {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok())
    };
    let rate_remaining = header_num("x-ratelimit-remaining");
    let rate_reset = header_num("x-ratelimit-reset");
    let bytes = response.bytes().await?;
    if bytes.len() > MAX_BODY_BYTES {
        bail!("GitHub API response from {guarded} is larger than 5MB; refusing to fetch it");
    }
    Ok(ApiResponse {
        status,
        body: String::from_utf8_lossy(&bytes).into_owned(),
        rate_remaining,
        rate_reset,
    })
}

/// Human-readable rate-limit message for a GitHub API response, or `None`
/// when the response is not a rate-limit rejection. GitHub signals an
/// exhausted unauthenticated bucket with 403 (or 429) plus
/// `x-ratelimit-remaining: 0`; a 403 with quota left is a genuine
/// authorization failure and is not reported as a rate limit (same rule
/// as the codebase's own `update_rate_limit` module).
fn rate_limit_message(
    status: reqwest::StatusCode,
    rate_remaining: Option<u64>,
    rate_reset: Option<u64>,
    now_epoch_secs: u64,
) -> Option<String> {
    if status != reqwest::StatusCode::FORBIDDEN && status != reqwest::StatusCode::TOO_MANY_REQUESTS
    {
        return None;
    }
    if status == reqwest::StatusCode::FORBIDDEN && rate_remaining != Some(0) {
        return None;
    }
    let wait = rate_reset
        .and_then(|reset| reset.checked_sub(now_epoch_secs))
        .map(|secs| {
            if secs < 90 {
                format!("about a minute")
            } else {
                format!("about {} minutes", secs.div_ceil(60))
            }
        })
        .unwrap_or_else(|| "up to an hour".to_string());
    Some(format!(
        "GitHub API rate limit reached: unauthenticated requests are limited \
         to 60 per hour, shared with everything else on this machine and \
         network. The limit resets in {wait} — try again later. Nothing was \
         fetched, so there is nothing to summarize."
    ))
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Repo metadata from `GET /repos/<owner>/<repo>`.
#[derive(Debug, Clone)]
struct RepoMeta {
    full_name: String,
    description: Option<String>,
    default_branch: String,
    language: Option<String>,
    stars: u64,
    forks: u64,
}

fn parse_repo_meta(value: &Value) -> Option<RepoMeta> {
    Some(RepoMeta {
        full_name: value.get("full_name")?.as_str()?.to_string(),
        description: value
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_string),
        default_branch: value
            .get("default_branch")
            .and_then(Value::as_str)
            .unwrap_or("main")
            .to_string(),
        language: value
            .get("language")
            .and_then(Value::as_str)
            .map(str::to_string),
        stars: value
            .get("stargazers_count")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        forks: value
            .get("forks_count")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    })
}

/// Top languages from `GET /repos/<owner>/<repo>/languages`
/// (`{"Rust": 12345, …}`) as (language, share of total bytes), most bytes
/// first, at most `limit` entries.
fn top_languages(value: &Value, limit: usize) -> Vec<(String, f64)> {
    let object = match value.as_object() {
        Some(object) => object,
        None => return Vec::new(),
    };
    let total: u64 = object.values().filter_map(Value::as_u64).sum();
    if total == 0 {
        return Vec::new();
    }
    let mut pairs: Vec<(String, u64)> = object
        .iter()
        .filter_map(|(name, bytes)| bytes.as_u64().map(|bytes| (name.clone(), bytes)))
        .filter(|(_, bytes)| *bytes > 0)
        .collect();
    pairs.sort_by(|a, b| b.1.cmp(&a.1));
    pairs
        .into_iter()
        .take(limit)
        .map(|(name, bytes)| (name, bytes as f64 / total as f64))
        .collect()
}

/// One entry of a recursive git tree.
#[derive(Debug, Clone)]
struct TreeEntry {
    path: String,
    /// "blob" or "tree".
    entry_type: String,
    size: u64,
}

fn parse_tree(value: &Value) -> (Vec<TreeEntry>, bool) {
    let mut entries = Vec::new();
    if let Some(tree) = value.get("tree").and_then(Value::as_array) {
        for item in tree {
            if let Some(path) = item.get("path").and_then(Value::as_str) {
                entries.push(TreeEntry {
                    path: path.to_string(),
                    entry_type: item
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("blob")
                        .to_string(),
                    size: item.get("size").and_then(Value::as_u64).unwrap_or(0),
                });
            }
        }
    }
    let truncated = value
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    (entries, truncated)
}

/// True when a tree path lives under a skipped directory (vendored,
/// generated, build or dependency output) at any depth.
fn is_skipped_path(path: &str) -> bool {
    path.split('/')
        .any(|segment| GITHUB_SKIP_DIRS.contains(&segment))
}

/// True when a path looks like a binary or otherwise unreadable file.
fn is_binary_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let file_name = lower.rsplit('/').next().unwrap_or(&lower);
    // `foo.min.js` / `foo.min.css` are generated bundles, not source.
    if file_name.ends_with(".min.js") || file_name.ends_with(".min.css") {
        return true;
    }
    let ext = file_name.rsplit('.').next().unwrap_or("");
    BINARY_EXTENSIONS.contains(&ext)
}

/// Filter a recursive tree to the entries worth showing: skip vendored /
/// generated paths, keep at most `MAX_TREE_ENTRIES`, and report how many
/// entries the filter dropped and how many the tree had in total.
fn filter_tree(entries: Vec<TreeEntry>) -> (Vec<TreeEntry>, usize, usize) {
    let total = entries.len();
    let mut kept: Vec<TreeEntry> = entries
        .into_iter()
        .filter(|entry| !is_skipped_path(&entry.path))
        .collect();
    let dropped = total - kept.len();
    kept.truncate(MAX_TREE_ENTRIES);
    (kept, dropped, total)
}

/// The root README of a tree, if one exists: `README` in any case, with
/// any extension, `.md` preferred. Nested READMEs are not considered —
/// only the one that describes the repo (or directory) itself.
fn find_readme(entries: &[TreeEntry], prefix: &str) -> Option<TreeEntry> {
    let mut best: Option<&TreeEntry> = None;
    for entry in entries {
        if entry.entry_type != "blob" {
            continue;
        }
        let Some(rest) = entry.path.strip_prefix(prefix) else {
            continue;
        };
        if rest.contains('/') {
            continue;
        }
        let lower = rest.to_ascii_lowercase();
        let stem = lower.split('.').next().unwrap_or("");
        if stem != "readme" {
            continue;
        }
        let is_md = lower.ends_with(".md") || lower.ends_with(".markdown");
        match best {
            None => best = Some(entry),
            Some(current) => {
                let current_lower = current
                    .path
                    .strip_prefix(prefix)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let current_is_md =
                    current_lower.ends_with(".md") || current_lower.ends_with(".markdown");
                if is_md && !current_is_md {
                    best = Some(entry);
                }
            }
        }
    }
    best.cloned()
}

/// Pick the key files to sample from a (filtered) tree, in priority order:
/// manifests first, then entry points, then CI workflows and Docker/
/// build files. READMEs are handled separately and never picked here.
/// At most `MAX_KEY_FILES` files, all text, all within the per-file size
/// cap.
fn select_key_files(entries: &[TreeEntry], prefix: &str) -> Vec<TreeEntry> {
    const MANIFESTS: &[&str] = &[
        "Cargo.toml",
        "package.json",
        "pyproject.toml",
        "go.mod",
        "composer.json",
        "Gemfile",
        "pom.xml",
        "build.gradle",
        "requirements.txt",
    ];
    const ENTRY_POINTS: &[&str] = &[
        "src/lib.rs",
        "src/main.rs",
        "main.py",
        "app.py",
        "index.js",
        "index.ts",
        "src/index.ts",
        "src/index.js",
        "src/main.py",
        "main.go",
        "cmd/main.go",
        "index.html",
    ];
    const BUILD_FILES: &[&str] = &[
        "Dockerfile",
        "docker-compose.yml",
        "docker-compose.yaml",
        "Makefile",
        "CMakeLists.txt",
    ];
    let mut picked: Vec<TreeEntry> = Vec::new();
    let mut take = |name: &str| {
        if picked.len() >= MAX_KEY_FILES {
            return;
        }
        if let Some(entry) = entries.iter().find(|entry| {
            entry.entry_type == "blob"
                && entry
                    .path
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest == name)
                && entry.size <= MAX_REPO_FILE_BYTES as u64
                && !is_binary_path(&entry.path)
        }) {
            if !picked.iter().any(|taken| taken.path == entry.path) {
                picked.push(entry.clone());
            }
        }
    };
    for name in MANIFESTS {
        take(name);
    }
    for name in ENTRY_POINTS {
        take(name);
    }
    for name in BUILD_FILES {
        take(name);
    }
    // Up to two CI workflow files.
    let mut workflows = 0;
    for entry in entries {
        if picked.len() >= MAX_KEY_FILES || workflows >= 2 {
            break;
        }
        let Some(rest) = entry.path.strip_prefix(prefix) else {
            continue;
        };
        if entry.entry_type == "blob"
            && (rest.starts_with(".github/workflows/")
                && (rest.ends_with(".yml") || rest.ends_with(".yaml")))
            && entry.size <= MAX_REPO_FILE_BYTES as u64
        {
            picked.push(entry.clone());
            workflows += 1;
        }
    }
    picked
}

/// Render a filtered tree as an indented listing, capped at
/// `MAX_TREE_CHARS` characters (cut at a line boundary, with a note about
/// how many entries were left out).
fn render_tree(entries: &[TreeEntry], prefix: &str, total: usize) -> String {
    let mut out = String::new();
    let mut shown = 0;
    for entry in entries {
        let Some(rest) = entry.path.strip_prefix(prefix) else {
            continue;
        };
        if rest.is_empty() {
            continue;
        }
        let depth = rest.matches('/').count();
        let name = rest.rsplit('/').next().unwrap_or(rest);
        let line = if entry.entry_type == "tree" {
            format!("{}{}/\n", "  ".repeat(depth), name)
        } else {
            format!("{}{}\n", "  ".repeat(depth), name)
        };
        if out.chars().count() + line.chars().count() > MAX_TREE_CHARS && shown > 0 {
            break;
        }
        out.push_str(&line);
        shown += 1;
    }
    let remaining = total.saturating_sub(shown);
    if remaining > 0 {
        out.push_str(&format!("… and {remaining} more entries\n"));
    }
    out
}

/// Decode the HTML entities that show up in captions and meta tags.
/// `&amp;` goes last so `&amp;lt;` collapses to `&lt;`, not `<`.
fn decode_entities(text: &str) -> String {
    let mut out = text
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'");
    // Decimal numeric entities such as `&#233;`.
    while let Some(start) = out.find("&#") {
        let rest = &out[start + 2..];
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if digits.is_empty() || !rest[digits.len()..].starts_with(';') {
            break;
        }
        let replacement = u32::from_str_radix(&digits, 10)
            .ok()
            .and_then(char::from_u32)
            .map(|c| c.to_string())
            .unwrap_or_default();
        out.replace_range(start..start + 2 + digits.len() + 1, &replacement);
    }
    out.replace("&amp;", "&")
}

/// Read one `name="value"` attribute out of a tag fragment.
fn tag_attr(tag: &str, name: &str) -> Option<String> {
    let needle = format!("{name}=\"");
    let start = tag.find(&needle)? + needle.len();
    let end = tag[start..].find('"')? + start;
    Some(tag[start..end].to_string())
}

/// Parse the `<transcript_list>` XML from `timedtext?type=list`.
fn parse_track_list(xml: &str) -> Vec<CaptionTrack> {
    let mut tracks = Vec::new();
    for fragment in xml.split("<track").skip(1) {
        let tag_end = fragment.find('>').unwrap_or(fragment.len());
        let tag = &fragment[..tag_end];
        if let Some(lang_code) = tag_attr(tag, "lang_code") {
            tracks.push(CaptionTrack {
                lang_code,
                name: tag_attr(tag, "name").unwrap_or_default(),
                auto_generated: tag_attr(tag, "kind").as_deref() == Some("asr"),
            });
        }
    }
    tracks
}

/// Parse a `fmt=json3` transcript: every event's segments joined into one
/// line of text, lines joined with spaces.
fn parse_json3_transcript(json_text: &str) -> Result<String> {
    let value: Value =
        serde_json::from_str(json_text).context("summarize: bad json3 transcript")?;
    let mut lines = Vec::new();
    if let Some(events) = value.get("events").and_then(Value::as_array) {
        for event in events {
            let mut line = String::new();
            if let Some(segs) = event.get("segs").and_then(Value::as_array) {
                for seg in segs {
                    if let Some(text) = seg.get("utf8").and_then(Value::as_str) {
                        line.push_str(text);
                    }
                }
            }
            let line = collapse_whitespace(&decode_entities(&line));
            if !line.is_empty() {
                lines.push(line);
            }
        }
    }
    Ok(lines.join(" "))
}

/// All caption tracks in preference order: the requested language first
/// (manual before auto), then English (manual before auto), then any
/// manual track, then any auto-generated track in any language. The old
/// `pick_track` returned only the single best track; when that track's
/// fetch came back empty the tool gave up even though other tracks
/// existed — the caller now tries every track in this order instead.
fn ordered_tracks<'a>(
    tracks: &'a [CaptionTrack],
    preferred: Option<&str>,
) -> Vec<&'a CaptionTrack> {
    fn score(track: &CaptionTrack, preferred: Option<&str>) -> u8 {
        let wanted = preferred == Some(track.lang_code.as_str());
        match (
            wanted,
            track.lang_code.as_str() == "en",
            track.auto_generated,
        ) {
            (true, _, false) => 0,
            (true, _, true) => 1,
            (false, true, false) => 2,
            (false, true, true) => 3,
            (false, false, false) => 4,
            (false, false, true) => 5,
        }
    }
    let mut ordered: Vec<&CaptionTrack> = tracks.iter().collect();
    ordered.sort_by_key(|track| score(track, preferred));
    ordered
}

/// The `timedtext` URL that returns `track` as a json3 transcript.
fn timedtext_url(video_id: &str, track: &CaptionTrack) -> String {
    let mut url = format!(
        "https://www.youtube.com/api/timedtext?v={video_id}&lang={}&fmt=json3",
        url::form_urlencoded::byte_serialize(track.lang_code.as_bytes()).collect::<String>()
    );
    if !track.name.is_empty() {
        url.push_str(&format!(
            "&name={}",
            url::form_urlencoded::byte_serialize(track.name.as_bytes()).collect::<String>()
        ));
    }
    url
}

/// One caption track from the watch page's `ytInitialPlayerResponse`:
/// the list `timedtext?type=list` returns omits auto-generated tracks,
/// but the player response lists them with a direct `baseUrl`.
#[derive(Debug, Clone)]
struct PlayerCaptionTrack {
    lang_code: String,
    name: String,
    auto_generated: bool,
    base_url: String,
}

/// Extract the JSON object that follows `marker` in `html`, matching
/// braces while respecting string literals (descriptions contain braces).
/// Used for `ytInitialPlayerResponse` in the watch page.
fn extract_json_object_after(html: &str, marker: &str) -> Option<Value> {
    let at = html.find(marker)?;
    let rest = &html[at + marker.len()..];
    let start = rest.find('{')?;
    let bytes = rest.as_bytes();
    let mut depth: i32 = 0;
    let mut in_string = false;
    let mut escaped = false;
    let mut index = start;
    while index < bytes.len() {
        let byte = bytes[index];
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
        } else if byte == b'"' {
            in_string = true;
        } else if byte == b'{' {
            depth += 1;
        } else if byte == b'}' {
            depth -= 1;
            if depth == 0 {
                return serde_json::from_str(&rest[start..=index]).ok();
            }
        }
        index += 1;
    }
    None
}

/// The watch page's `ytInitialPlayerResponse` object, if the page
/// contains one.
fn extract_player_response(html: &str) -> Option<Value> {
    extract_json_object_after(html, "ytInitialPlayerResponse")
}

/// Caption tracks from a player response. Tracks whose URL is behind a
/// `signatureCipher` (no plain `baseUrl`) are skipped — deciphering the
/// signature would mean reimplementing yt-dlp, and the caller reports
/// how many were skipped.
fn parse_player_caption_tracks(player: &Value) -> (Vec<PlayerCaptionTrack>, usize) {
    let mut tracks = Vec::new();
    let mut skipped = 0;
    let Some(list) = player
        .get("captions")
        .and_then(|captions| captions.get("playerCaptionsTracklistRenderer"))
        .and_then(|renderer| renderer.get("captionTracks"))
        .and_then(Value::as_array)
    else {
        return (tracks, skipped);
    };
    for track in list {
        let Some(base_url) = track.get("baseUrl").and_then(Value::as_str) else {
            skipped += 1;
            continue;
        };
        let lang_code = track
            .get("languageCode")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if lang_code.is_empty() {
            skipped += 1;
            continue;
        }
        let name = track
            .get("name")
            .and_then(|name| name.get("simpleText"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        tracks.push(PlayerCaptionTrack {
            lang_code,
            name,
            auto_generated: track.get("kind").and_then(Value::as_str) == Some("asr"),
            base_url: base_url.to_string(),
        });
    }
    (tracks, skipped)
}

/// Force a caption `baseUrl` to return json3: replace an existing
/// `fmt=` value, or append `fmt=json3`.
fn with_json3_format(url: &str) -> String {
    if url.contains("fmt=") {
        let mut out = String::new();
        for pair in url.split('&') {
            if !out.is_empty() {
                out.push('&');
            }
            if pair.starts_with("fmt=") {
                out.push_str("fmt=json3");
            } else {
                out.push_str(pair);
            }
        }
        out
    } else if url.contains('?') {
        format!("{url}&fmt=json3")
    } else {
        format!("{url}?fmt=json3")
    }
}

/// Parse a WebVTT transcript (what Invidious returns for a caption
/// track): drop the header, cue numbers and `00:00:00.000 --> …`
/// timestamp lines, keep the cue text. Anything that is not WebVTT
/// (e.g. a JSON error body) returns empty.
fn parse_webvtt(text: &str) -> String {
    let text = text.trim_start_matches('\u{feff}');
    if !text.starts_with("WEBVTT") {
        return String::new();
    }
    let mut lines = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty()
            || line.starts_with("WEBVTT")
            || line.starts_with("Kind:")
            || line.starts_with("Language:")
            || line.contains("-->")
            || line.chars().all(|c| c.is_ascii_digit())
        {
            continue;
        }
        lines.push(collapse_whitespace(&decode_entities(line)));
    }
    lines.retain(|line| !line.is_empty());
    lines.join(" ")
}

/// `183000` milliseconds → `"3:03"`, `3661000` → `"1:01:01"`.
fn format_chapter_timestamp(millis: u64) -> String {
    let total_seconds = millis / 1000;
    let hours = total_seconds / 3600;
    let minutes = (total_seconds % 3600) / 60;
    let seconds = total_seconds % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// Chapters from a player response:
/// `playerOverlays…markersMap` entry with key `DESCRIPTION`, whose
/// `chapters` carry a title and a start time. Returns
/// `(timestamp, title)` pairs in order.
fn parse_chapters(player: &Value) -> Vec<(String, String)> {
    let mut chapters = Vec::new();
    let Some(markers) = player
        .get("playerOverlays")
        .and_then(|overlays| overlays.get("playerOverlayRenderer"))
        .and_then(|renderer| renderer.get("decoratedPlayerBarRenderer"))
        .and_then(|renderer| renderer.get("decoratedPlayerBarRenderer"))
        .and_then(|renderer| renderer.get("playerBarMultiMarkersMapRenderer"))
        .and_then(|renderer| renderer.get("markersMap"))
        .and_then(Value::as_array)
    else {
        return chapters;
    };
    for marker in markers {
        if marker.get("key").and_then(Value::as_str) != Some("DESCRIPTION") {
            continue;
        }
        let Some(list) = marker
            .get("value")
            .and_then(|value| value.get("chapters"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for chapter in list {
            let Some(renderer) = chapter.get("chapterRenderer") else {
                continue;
            };
            let title = renderer
                .get("title")
                .and_then(|title| title.get("simpleText"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let start = renderer
                .get("timeRangeStartMillis")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if !title.is_empty() {
                chapters.push((format_chapter_timestamp(start), title));
            }
        }
    }
    chapters
}

/// Build a `multipart/form-data` body for the Whisper audio-transcriptions
/// call by hand: reqwest here is built without the `multipart` feature,
/// so there is no `reqwest::multipart::Form` to use. Pure function, so it
/// is unit-tested instead of live-tested.
fn build_whisper_multipart(boundary: &str, filename: &str, audio: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nwhisper-1\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: {}\r\n\r\n",
            audio_content_type(filename)
        )
        .as_bytes(),
    );
    body.extend_from_slice(audio);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

/// Best-guess MIME type for an audio file by extension, for the Whisper
/// upload. Unknown extensions fall back to `application/octet-stream`,
/// which the API still accepts.
fn audio_content_type(filename: &str) -> &'static str {
    match filename
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        "webm" => "audio/webm",
        "ogg" => "audio/ogg",
        "flac" => "audio/flac",
        "opus" => "audio/opus",
        _ => "application/octet-stream",
    }
}

/// Collapse runs of whitespace to single spaces and trim.
fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// First `<title>…</title>` in `html`, entities decoded.
fn extract_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let start = lower.find("<title>")? + "<title>".len();
    let end = lower[start..].find("</title>")? + start;
    let title = collapse_whitespace(&decode_entities(&html[start..end]));
    (!title.is_empty()).then_some(title)
}

/// Value of a `<meta property="og:…" content="…">` (or `name="…"`) tag.
fn extract_meta_content(html: &str, property: &str) -> Option<String> {
    let needle = format!("property=\"{property}\"");
    let at = html
        .find(&needle)
        .or_else(|| html.find(&format!("name=\"{property}\"")))?;
    let after = &html[at..];
    let content_at = after.find("content=\"")? + "content=\"".len();
    let end = after[content_at..].find('"')? + content_at;
    let value = collapse_whitespace(&decode_entities(&after[content_at..end]));
    (!value.is_empty()).then_some(value)
}

/// `lang="…"` on the `<html>` tag, if present.
fn extract_page_language(html: &str) -> Option<String> {
    let head_end = html.find('>').unwrap_or(html.len().min(512));
    let head = &html[..head_end];
    tag_attr(head, "lang").filter(|lang| !lang.is_empty())
}

/// Outcome of the optional audio-transcription step.
enum TranscribeResult {
    /// The audio was transcribed; the text is the transcript.
    Transcribed(String),
    /// Not attempted: a prerequisite is missing (no yt-dlp, no key).
    /// The string says what is missing.
    Unavailable(String),
    /// Attempted and failed; the string says why.
    Failed(String),
}

/// Outcome of the optional WayinVideo step.
enum WayinResult {
    /// Wayin returned a transcript of the video's audio. The `f64` is
    /// the `cost_usage` (API Units) the response reported, if any.
    Transcript(String, Option<f64>),
    /// The transcript task failed or returned nothing, but Wayin's
    /// summarization task produced a summary. The text is Wayin's AI
    /// summary — never a transcript. The `f64` is the reported
    /// `cost_usage`, if any.
    Summary(String, Option<f64>),
    /// Not attempted: `WAYIN_API_KEY` is not set in the environment.
    /// The string says so.
    Unavailable(String),
    /// Attempted and failed; the string says why.
    Failed(String),
}

/// `true` when `url` is a short-form / social video link WayinVideo can
/// transcribe but the YouTube caption steps cannot handle at all:
/// Instagram/Facebook reels, TikTok, Vimeo, Dailymotion, Kick, Twitch
/// and Rumble. YouTube is deliberately NOT included — YouTube URLs go
/// through `summarize_youtube`, where Wayin is a fallback, not the
/// primary path. For Instagram/Facebook the path must look like video
/// content (`/reel/`, `/reels/`, `/p/`, `/watch`, `/videos/`,
/// `/share/`), so a plain profile page still falls through to the
/// page path instead of being sent to Wayin and failing there.
fn is_wayin_video_url(raw_url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw_url.trim()) else {
        return false;
    };
    let host = parsed
        .host_str()
        .unwrap_or("")
        .trim_start_matches("www.")
        .to_ascii_lowercase();
    let path = parsed.path().to_ascii_lowercase();
    let segments: Vec<&str> = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    match host.as_str() {
        "tiktok.com" => {
            // vm.tiktok.com short links are a separate host below;
            // tiktok.com video pages are /@user/video/<id>.
            segments.windows(2).any(|pair| pair[0] == "video") || segments.first() == Some(&"video")
        }
        "vm.tiktok.com" => !segments.is_empty(),
        "instagram.com" => segments.first().is_some_and(|first| {
            matches!(
                *first,
                "reel" | "reels" | "p" | "watch" | "videos" | "share"
            )
        }),
        "facebook.com" | "fb.watch" => {
            host == "fb.watch"
                || segments.first().is_some_and(|first| {
                    matches!(*first, "reel" | "reels" | "watch" | "videos" | "share")
                })
        }
        "vimeo.com" => segments
            .first()
            .is_some_and(|first| first.chars().all(|c| c.is_ascii_digit())),
        "dailymotion.com" => segments.first() == Some(&"video"),
        "kick.com" => segments
            .first()
            .is_some_and(|first| matches!(*first, "video" | "videos" | "clips" | "clip")),
        "twitch.tv" => segments
            .first()
            .is_some_and(|first| matches!(*first, "videos" | "video" | "clip" | "clips")),
        "rumble.com" => segments.first().is_some_and(|first| {
            first.starts_with('v') || matches!(*first, "video" | "videos" | "clip" | "clips")
        }),
        _ => false,
    }
}

/// The task id from a Wayin submit response:
/// `{"data": {"id": "trans_proj_001", "status": "CREATED"}}`.
fn parse_wayin_task_id(json_text: &str) -> Option<String> {
    let value: Value = serde_json::from_str(json_text).ok()?;
    value
        .get("data")
        .and_then(|data| data.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

/// `(status, error_message, cost_usage)` from a Wayin results response.
/// `status` is one of `CREATED`, `QUEUED`, `ONGOING`, `SUCCEEDED`,
/// `FAILED`; `error_message` is only present on `FAILED`.
fn parse_wayin_status(json_text: &str) -> (String, Option<String>, Option<f64>) {
    let Ok(value) = serde_json::from_str::<Value>(json_text) else {
        return ("UNKNOWN".to_string(), None, None);
    };
    let data = value.get("data");
    let status = data
        .and_then(|data| data.get("status"))
        .and_then(Value::as_str)
        .unwrap_or("UNKNOWN")
        .to_string();
    let error = data
        .and_then(|data| data.get("error_message"))
        .and_then(Value::as_str)
        .filter(|message| !message.is_empty())
        .map(str::to_string);
    let cost = data
        .and_then(|data| data.get("cost_usage"))
        .and_then(Value::as_f64);
    (status, error, cost)
}

/// The transcript from a Wayin `GET /transcripts/results/{id}` body:
/// `data.transcript` is a list of segments (`text`, `speaker`, `start`,
/// `end` in milliseconds). Segments are joined with spaces; a
/// `[Speaker N]` marker is inserted when the speaker changes, so the
/// diarization is not silently flattened. Returns the text and the
/// reported `cost_usage`, if any. `None` when the body has no usable
/// transcript segments.
fn parse_wayin_transcript(json_text: &str) -> Option<(String, Option<f64>)> {
    let value: Value = serde_json::from_str(json_text).ok()?;
    let data = value.get("data")?;
    let segments = data.get("transcript")?.as_array()?;
    let mut out = String::new();
    let mut current_speaker: Option<String> = None;
    for segment in segments {
        let Some(text) = segment.get("text").and_then(Value::as_str) else {
            continue;
        };
        let text = collapse_whitespace(text);
        if text.is_empty() {
            continue;
        }
        if let Some(speaker) = segment.get("speaker").and_then(Value::as_str) {
            if current_speaker.as_deref() != Some(speaker) {
                current_speaker = Some(speaker.to_string());
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(&format!("[{speaker}] "));
            }
        }
        if !out.is_empty() && !out.ends_with(' ') {
            out.push(' ');
        }
        out.push_str(&text);
    }
    let text = out.trim().to_string();
    if text.is_empty() {
        return None;
    }
    let cost = data.get("cost_usage").and_then(Value::as_f64);
    Some((text, cost))
}

/// The summary from a Wayin `GET /summaries/results/{id}` body:
/// `data.summary` plus the timeline highlights rendered as
/// `mm:ss` — section lines, so the result reads as a structured
/// overview rather than one flat paragraph. Returns the text and the
/// reported `cost_usage`, if any. `None` when the body has no summary
/// text and no highlights.
fn parse_wayin_summary(json_text: &str) -> Option<(String, Option<f64>)> {
    let value: Value = serde_json::from_str(json_text).ok()?;
    let data = value.get("data")?;
    let mut out = String::new();
    if let Some(summary) = data.get("summary").and_then(Value::as_str) {
        let summary = collapse_whitespace(summary);
        if !summary.is_empty() {
            out.push_str(&summary);
        }
    }
    if let Some(highlights) = data.get("highlights").and_then(Value::as_array) {
        for highlight in highlights {
            let start = highlight.get("start").and_then(Value::as_u64).unwrap_or(0);
            let desc = highlight
                .get("desc")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if desc.is_empty() {
                continue;
            }
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&format!("{} {desc}", format_chapter_timestamp(start)));
        }
    }
    let text = out.trim().to_string();
    if text.is_empty() {
        return None;
    }
    let cost = data.get("cost_usage").and_then(Value::as_f64);
    Some((text, cost))
}

/// Classify a failed Wayin HTTP response, so the caller can report the
/// cause in plain words and decide whether the next fallback is worth
/// trying. Wayin's own status-code docs: 403 = invalid/missing key,
/// 400 with an "insufficient" message = no API Units left (no task
/// created, nothing deducted), 429 = rate/concurrency limit, 400
/// otherwise = bad request (e.g. unsupported video).
fn classify_wayin_error(status: reqwest::StatusCode, body: &str) -> &'static str {
    if status == reqwest::StatusCode::FORBIDDEN {
        "WayinVideo rejected the API key (HTTP 403) — the key may be invalid"
    } else if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        "WayinVideo rate limit reached (HTTP 429) — try again later"
    } else if status == reqwest::StatusCode::BAD_REQUEST
        && body.to_ascii_lowercase().contains("insufficient")
    {
        "WayinVideo API Units are insufficient — buy more in the WayinVideo dashboard; no units were deducted"
    } else if status == reqwest::StatusCode::BAD_REQUEST {
        "WayinVideo rejected the video (HTTP 400) — it may be private, removed, or in an unsupported format"
    } else {
        "WayinVideo returned an error"
    }
}

/// Do not flash a console window for helper processes on Windows.
#[cfg(windows)]
fn hide_helper_console(cmd: &mut tokio::process::Command) {
    use std::os::windows::process::CommandExt as _;
    // CREATE_NO_WINDOW
    cmd.as_std_mut().creation_flags(0x0800_0000);
}

#[cfg(not(windows))]
fn hide_helper_console(_cmd: &mut tokio::process::Command) {}

/// Run a helper binary (`yt-dlp`, `ffmpeg`) with a timeout, piping
/// output. Mirrors the `run_command` shape in install_uninstall.rs.
async fn run_helper(
    program: &str,
    args: &[String],
    timeout: Duration,
) -> Result<std::process::Output> {
    let mut command = tokio::process::Command::new(program);
    hide_helper_console(&mut command);
    command
        .args(args)
        .kill_on_drop(true)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    match tokio::time::timeout(timeout, command.output()).await {
        Err(_) => bail!("{program} timed out after {}s", timeout.as_secs()),
        Ok(Err(error)) => Err(anyhow::anyhow!("failed to run {program}: {error}")),
        Ok(Ok(output)) => Ok(output),
    }
}

/// `true` when `program` runs and exits 0 for `--version`.
async fn helper_available(program: &str) -> bool {
    let mut command = tokio::process::Command::new(program);
    hide_helper_console(&mut command);
    command
        .arg("--version")
        .kill_on_drop(true)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    matches!(
        tokio::time::timeout(HELPER_PROBE_TIMEOUT, command.status()).await,
        Ok(Ok(status)) if status.success()
    )
}

/// The single audio file yt-dlp left in `dir`, if any.
fn find_downloaded_audio(dir: &std::path::Path) -> Option<std::path::PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .find_map(|entry| {
            let path = entry.path();
            if path.is_file() { Some(path) } else { None }
        })
}

/// Split `text` into chunks of at most `chunk_chars` characters, cutting at
/// a line break near the limit when one exists so sentences are not split
/// mid-word more than necessary. Char-based, so multi-byte text is safe.
fn chunk_text(text: &str, chunk_chars: usize) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut rest = text;
    while rest.chars().count() > chunk_chars {
        let cut = rest
            .char_indices()
            .nth(chunk_chars)
            .map(|(index, _)| index)
            .unwrap_or(rest.len());
        let window = &rest[..cut];
        let split_at = window
            .rfind('\n')
            .filter(|index| *index > chunk_chars / 2)
            .map(|index| index + 1)
            .unwrap_or(cut);
        chunks.push(rest[..split_at].trim().to_string());
        rest = rest[split_at..].trim_start();
    }
    if !rest.trim().is_empty() {
        chunks.push(rest.trim().to_string());
    }
    chunks
        .into_iter()
        .filter(|chunk| !chunk.is_empty())
        .collect()
}

/// Render the final tool output: metadata header, then the content in
/// numbered chunks, then the instruction for the model to write the summary.
fn render_output(
    title: Option<&str>,
    url: &str,
    content_type: &str,
    language: Option<&str>,
    source: &str,
    note: Option<&str>,
    text: &str,
    budget: usize,
    detail: &str,
) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Source: {}\nURL: {url}\nType: {content_type}\n",
        title.unwrap_or("(untitled)")
    ));
    if let Some(language) = language {
        out.push_str(&format!("Language: {language}\n"));
    }
    out.push_str(&format!("Content from: {source}\n"));
    if let Some(note) = note {
        out.push_str(&format!("Note: {note}\n"));
    }
    let chunks = chunk_text(text, CHUNK_CHARS);
    let mut kept = String::new();
    let mut kept_chunks = 0;
    for chunk in &chunks {
        if kept.chars().count() + chunk.chars().count() > budget && kept_chunks > 0 {
            break;
        }
        if !kept.is_empty() {
            kept.push('\n');
        }
        kept.push_str(chunk);
        kept_chunks += 1;
        if kept.chars().count() >= budget {
            break;
        }
    }
    let total_chars = text.chars().count();
    out.push_str(&format!(
        "Content: {total_chars} characters in {} chunks; showing {kept_chunks} chunk(s) \
         (first {} characters, detail: {detail})\n\n",
        chunks.len(),
        kept.chars().count()
    ));
    for (index, chunk) in chunk_text(&kept, CHUNK_CHARS).iter().enumerate() {
        out.push_str(&format!(
            "--- Chunk {}/{kept_chunks} ---\n{chunk}\n\n",
            index + 1
        ));
    }
    out.push_str(&format!("Write a {detail} summary of the content above."));
    out
}

#[async_trait]
impl Tool for SummarizeTool {
    fn name(&self) -> &str {
        "summarize"
    }

    fn description(&self) -> &str {
        "Fetch a web page, a YouTube video, a short-form/social video, or a GitHub repository and return \
         its clean text in chunks so you can summarize it. Pages: strips \
         HTML/scripts/styles and returns the readable text. YouTube: returns \
         the video transcript (captions) — every caption track is tried, \
         including auto-generated tracks in any language, and the watch \
         page's caption list is read too, since it lists auto tracks the \
         caption endpoint omits. If no captions exist anywhere, it tries \
         the Invidious captions mirror, then WayinVideo transcription \
         (which needs no captions, but needs WAYIN_API_KEY set in the \
         environment and consumes WayinVideo API Units), then transcribes \
         the audio with OpenAI Whisper when yt-dlp is installed and \
         OPENAI_API_KEY is set, and otherwise returns the video's chapters \
         plus its description, clearly labelled — never presented as a \
         transcript. Short-form/social videos (Instagram/Facebook reels, \
         TikTok, Vimeo, Dailymotion, Kick, Twitch, Rumble) have no \
         captions to try, so they go straight to WayinVideo when \
         WAYIN_API_KEY is set, and are reported honestly when it is not. \
         If the video cannot be read at all it reports why instead of \
         inventing content. GitHub \
         repos: returns the repo metadata, language breakdown, file tree, \
         README and a sample of key files (manifests, entry points, CI \
         workflows), capped so a whole repo is never dumped; /tree/ URLs \
         summarize one directory and /blob/ URLs return one file. GitHub \
         gists: returns the gist's description, owner and file contents, \
         capped by the detail budget; a /<revision> segment pins one \
         revision and a #file-<slug> anchor returns just that one file. \
         This tool only fetches and prepares the text — you write the summary from \
         what it returns."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["url"],
            "properties": {
                "intent": super::intent_schema_property(),
                "url": {
                    "type": "string",
                    "description": "URL of the web page, YouTube video, short-form/social video, GitHub repository or GitHub gist to summarize. YouTube watch, Shorts, embed and youtu.be links all work. Instagram/Facebook reels, TikTok, Vimeo, Dailymotion, Kick, Twitch and Rumble links work via WayinVideo when WAYIN_API_KEY is set. GitHub repo URLs (github.com/<owner>/<repo>), /tree/<branch>/<path> directory URLs and /blob/<branch>/<path> file URLs all work. GitHub gist URLs (gist.github.com/<user>/<id>, optionally /<revision> and #file-<name>) all work."
                },
                "detail": {
                    "type": "string",
                    "enum": ["short", "medium", "detailed"],
                    "description": "How much source text to return for the summary: short (~6,000 chars), medium (~12,000, default) or detailed (~25,000)."
                },
                "language": {
                    "type": "string",
                    "description": "Preferred caption language code for YouTube videos (e.g. en, fr, ar). Falls back to English, then to any manual track, then to any auto-generated track in any language. Also used as the target language for WayinVideo transcription/summarization when that step runs."
                }
            }
        })
    }

    fn execution_class(&self, _input: &Value) -> ToolExecutionClass {
        ToolExecutionClass::ReadOnly
    }

    async fn execute(&self, input: Value, _ctx: ToolContext) -> Result<ToolOutput> {
        let params: SummarizeInput = serde_json::from_value(input)?;
        let url = params.url.trim().to_string();
        if url.is_empty() {
            bail!("summarize needs a non-empty `url`");
        }
        let detail = params.detail.trim().to_ascii_lowercase();
        let budget = detail_budget(&detail)?;
        if let Some(video_id) = extract_video_id(&url) {
            return self
                .summarize_youtube(&video_id, &url, &detail, budget, params.language.as_deref())
                .await;
        }
        if is_wayin_video_url(&url) {
            return self
                .summarize_wayin_video(&url, &detail, budget, params.language.as_deref())
                .await;
        }
        if let Some(gist) = parse_gist_url(&url) {
            return self.summarize_gist(&gist, &url, &detail, budget).await;
        }
        if let Some(target) = parse_github_url(&url) {
            return self.summarize_github(&target, &url, &detail, budget).await;
        }
        self.summarize_page(&url, &detail, budget).await
    }
}

impl SummarizeTool {
    async fn summarize_page(&self, url: &str, detail: &str, budget: usize) -> Result<ToolOutput> {
        let page = fetch_url(&self.client, url).await?;
        if !page.status.is_success() {
            return Ok(ToolOutput::new(format!(
                "Could not fetch {url}: HTTP {}.\nThe page could not be read, so there is \
                 nothing to summarize. The URL may be wrong, the site may be down, or it may \
                 block automated requests.",
                page.status
            )));
        }
        let content_type = page.content_type.to_ascii_lowercase();
        if content_type.contains("text/html") {
            let title =
                extract_title(&page.body).or_else(|| extract_meta_content(&page.body, "og:title"));
            let language = extract_page_language(&page.body);
            let text = super::webfetch::html_to_text(&page.body);
            if text.trim().is_empty() {
                return Ok(ToolOutput::new(format!(
                    "Fetched {url} but the page has no readable text (it may be \
                     JavaScript-rendered or image-only). Nothing to summarize."
                )));
            }
            return Ok(ToolOutput::new(render_output(
                title.as_deref(),
                &page.url,
                "page",
                language.as_deref(),
                "page-text",
                None,
                &text,
                budget,
                detail,
            )));
        }
        if content_type.starts_with("text/") || content_type.contains("json") {
            let title = page
                .url
                .rsplit('/')
                .next()
                .filter(|segment| !segment.is_empty());
            return Ok(ToolOutput::new(render_output(
                title,
                &page.url,
                "page",
                None,
                "page-text",
                None,
                &page.body,
                budget,
                detail,
            )));
        }
        Ok(ToolOutput::new(format!(
            "Fetched {url} but it is a {content_type} file, and text cannot be \
             extracted from that format. Nothing to summarize."
        )))
    }

    async fn summarize_youtube(
        &self,
        video_id: &str,
        _url: &str,
        detail: &str,
        budget: usize,
        language: Option<&str>,
    ) -> Result<ToolOutput> {
        let watch_url = format!("https://www.youtube.com/watch?v={video_id}");

        // Title/author from oEmbed — best effort; a failure here does not
        // block the transcript, which is the part that matters.
        let mut title: Option<String> = None;
        if let Ok(oembed) = fetch_url(
            &self.client,
            &format!(
                "https://www.youtube.com/oembed?url={}&format=json",
                url::form_urlencoded::byte_serialize(watch_url.as_bytes()).collect::<String>()
            ),
        )
        .await
        {
            if oembed.status.is_success() {
                if let Ok(value) = serde_json::from_str::<Value>(&oembed.body) {
                    title = value
                        .get("title")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    if let Some(author) = value.get("author_name").and_then(Value::as_str) {
                        title = Some(match title {
                            Some(title) => format!("{title} (by {author})"),
                            None => author.to_string(),
                        });
                    }
                }
            }
        }

        // Fallback chain for a video with no usable captions, in order:
        // 1a. every timedtext track, best first (the old code tried only
        //     the single best track and gave up when its fetch was empty);
        // 1b. caption tracks from the watch page's player response — it
        //     lists auto-generated tracks the list endpoint omits;
        // 2. the Invidious captions mirror (public, no key, best effort);
        // 3. WayinVideo transcription (then its summary as a fallback
        //     within the step), only when WAYIN_API_KEY is set — it
        //     transcribes the audio itself, so it needs no captions,
        //     and it costs API Units; 4. audio transcription via yt-dlp
        //     + OpenAI Whisper, only when both are available;
        // 5. chapters + description, labelled.
        // `tried` records what failed, so the final note can say why.
        let mut tried: Vec<String> = Vec::new();

        // 1a. List the caption tracks, then fetch each one as json3 until
        // one returns non-empty text.
        let list_url = format!("https://www.youtube.com/api/timedtext?v={video_id}&type=list");
        match fetch_url(&self.client, &list_url).await {
            Ok(list) if list.status.is_success() => {
                let tracks = parse_track_list(&list.body);
                if tracks.is_empty() {
                    tried.push("YouTube caption list is empty".to_string());
                }
                let mut failed_tracks = 0;
                for track in ordered_tracks(&tracks, language) {
                    match self.fetch_timedtext_track(video_id, track).await {
                        Some(text) => {
                            let note = track.auto_generated.then_some(
                                "Captions are auto-generated by YouTube and may \
                                 contain transcription errors.",
                            );
                            return Ok(ToolOutput::new(render_output(
                                title.as_deref(),
                                &watch_url,
                                "video",
                                Some(&track.lang_code),
                                "transcript",
                                note,
                                &text,
                                budget,
                                detail,
                            )));
                        }
                        None => failed_tracks += 1,
                    }
                }
                if failed_tracks > 0 {
                    tried.push(format!(
                        "{failed_tracks} caption track(s) from the list endpoint returned no usable transcript"
                    ));
                }
            }
            Ok(list) => {
                tried.push(format!(
                    "YouTube caption list returned HTTP {}",
                    list.status
                ));
            }
            Err(err) => {
                tried.push(format!("YouTube caption list request failed: {err}"));
            }
        }

        // The watch page is fetched once and reused: its player response
        // carries the caption tracks (1b) and the chapters (4), and its
        // meta tags carry the description (4).
        let watch = fetch_url(&self.client, &watch_url).await;
        let mut chapters: Vec<(String, String)> = Vec::new();
        if let Ok(page) = &watch {
            if page.status.is_success() {
                if let Some(player) = extract_player_response(&page.body) {
                    // 1b. Caption tracks from the player response.
                    let (player_tracks, skipped) = parse_player_caption_tracks(&player);
                    if skipped > 0 {
                        tried.push(format!(
                            "{skipped} player caption track(s) skipped (signed URL, needs yt-dlp)"
                        ));
                    }
                    for track in &player_tracks {
                        let url = with_json3_format(&track.base_url);
                        if let Ok(response) = fetch_url(&self.client, &url).await {
                            if response.status.is_success() {
                                if let Ok(text) = parse_json3_transcript(&response.body) {
                                    if !text.trim().is_empty() {
                                        let note = track.auto_generated.then_some(
                                            "Captions are auto-generated by YouTube and may \
                                             contain transcription errors.",
                                        );
                                        return Ok(ToolOutput::new(render_output(
                                            title.as_deref(),
                                            &watch_url,
                                            "video",
                                            Some(&track.lang_code),
                                            "transcript",
                                            note,
                                            &text,
                                            budget,
                                            detail,
                                        )));
                                    }
                                }
                            }
                        }
                    }
                    if !player_tracks.is_empty() {
                        tried.push(
                            "player caption tracks returned no usable transcript".to_string(),
                        );
                    }
                    chapters = parse_chapters(&player);
                }
            }
        }

        // 2. Invidious captions mirror — best effort, public, no key.
        if let Some((text, lang)) = self.fetch_invidious_captions(video_id, language).await {
            return Ok(ToolOutput::new(render_output(
                title.as_deref(),
                &watch_url,
                "video",
                Some(&lang),
                "transcript",
                Some(
                    "Transcript fetched via the Invidious captions mirror, not directly \
                     from YouTube; the track may be auto-generated and contain \
                     transcription errors.",
                ),
                &text,
                budget,
                detail,
            )));
        }
        tried.push(
            "Invidious captions mirror returned nothing (the instance may be down or blocking requests)"
                .to_string(),
        );

        // 3. WayinVideo — transcribes the audio itself, so it needs no
        // captions. Only when WAYIN_API_KEY is set; it costs API Units
        // (1 per minute of video, rounded up). The check happens
        // before any request, so a machine without the key skips this
        // step instantly.
        match tokio::time::timeout(WAYIN_TIMEOUT, self.wayin_transcribe(&watch_url, language)).await
        {
            Ok(WayinResult::Transcript(text, cost)) => {
                let note = format!(
                    "Transcribed by WayinVideo from the video's audio — no captions were needed. \
                     Machine transcription may contain errors, and speaker labels are WayinVideo's \
                     diarization. This used WayinVideo API Units (1 per minute of video, rounded up){}.",
                    cost.map(|cost| format!(" — this task reported {cost} units"))
                        .unwrap_or_default()
                );
                return Ok(ToolOutput::new(render_output(
                    title.as_deref(),
                    &watch_url,
                    "video",
                    language,
                    "wayin-transcript",
                    Some(&note),
                    &text,
                    budget,
                    detail,
                )));
            }
            Ok(WayinResult::Summary(text, cost)) => {
                let note = format!(
                    "WayinVideo's AI summary of the video — not a transcript. Summarize from what is written here; do not invent spoken content beyond it. \
                     This used WayinVideo API Units (1 per minute of video, rounded up){}.",
                    cost.map(|cost| format!(" — this task reported {cost} units"))
                        .unwrap_or_default()
                );
                return Ok(ToolOutput::new(render_output(
                    title.as_deref(),
                    &watch_url,
                    "video",
                    language,
                    "wayin-summary",
                    Some(&note),
                    &text,
                    budget,
                    detail,
                )));
            }
            Ok(WayinResult::Unavailable(reason)) => tried.push(reason),
            Ok(WayinResult::Failed(reason)) => tried.push(reason),
            Err(_) => tried.push(format!(
                "WayinVideo timed out after {}s",
                WAYIN_TIMEOUT.as_secs()
            )),
        }

        // 4. Audio transcription — only when its prerequisites exist.
        // The check happens before any download, so a machine without
        // yt-dlp or without an OpenAI key skips this step instantly.
        match tokio::time::timeout(TRANSCRIBE_TIMEOUT, self.transcribe_audio(video_id)).await {
            Ok(TranscribeResult::Transcribed(text)) => {
                return Ok(ToolOutput::new(render_output(
                    title.as_deref(),
                    &watch_url,
                    "video",
                    language,
                    "transcribed-audio",
                    Some(
                        "Transcribed from the video's audio with OpenAI Whisper \
                         (whisper-1) via yt-dlp. Machine transcription may contain \
                         errors, and timestamps are not available.",
                    ),
                    &text,
                    budget,
                    detail,
                )));
            }
            Ok(TranscribeResult::Unavailable(reason)) => tried.push(reason),
            Ok(TranscribeResult::Failed(reason)) => tried.push(reason),
            Err(_) => tried.push(format!(
                "audio transcription timed out after {}s",
                TRANSCRIBE_TIMEOUT.as_secs()
            )),
        }

        // 5. Chapters + description, labelled as what they are — never
        // presented as a transcript.
        match watch {
            Ok(page) if page.status.is_success() => {
                let page_title = title
                    .clone()
                    .or_else(|| extract_title(&page.body))
                    .or_else(|| extract_meta_content(&page.body, "og:title"));
                if let Some(description) = extract_meta_content(&page.body, "og:description") {
                    let mut text = String::new();
                    let source;
                    if chapters.is_empty() {
                        source = "description-only";
                    } else {
                        source = "chapters+description";
                        text.push_str("Chapters:\n");
                        for (timestamp, chapter_title) in &chapters {
                            text.push_str(&format!("{timestamp} {chapter_title}\n"));
                        }
                        text.push_str("\nDescription:\n");
                    }
                    text.push_str(&description);
                    let what = if chapters.is_empty() {
                        "the video description"
                    } else {
                        "the video's chapters and description"
                    };
                    let note = format!(
                        "No captions or transcript could be obtained for this video, so this is {what} — not the spoken content. Summarize only what is written here — do not invent video content. Tried and failed: {}.",
                        tried.join("; ")
                    );
                    return Ok(ToolOutput::new(render_output(
                        page_title.as_deref(),
                        &watch_url,
                        "video",
                        language,
                        source,
                        Some(&note),
                        &text,
                        budget,
                        detail,
                    )));
                }
                Ok(ToolOutput::new(format!(
                    "No captions are available for this video ({}) and no description \
                     could be read from its page, so there is nothing to summarize. Tried: {}.",
                    title.as_deref().unwrap_or(&watch_url),
                    tried.join("; ")
                )))
            }
            Ok(page) => Ok(ToolOutput::new(format!(
                "Could not summarize this video ({}): YouTube returned HTTP {}. \
                 The video may be age-restricted, private, or removed, or YouTube may \
                 be blocking the request. No captions, transcript, chapters or \
                 description could be read, so there is nothing to summarize. Tried: {}.",
                title.as_deref().unwrap_or(&watch_url),
                page.status,
                tried.join("; ")
            ))),
            Err(err) => Ok(ToolOutput::new(format!(
                "Could not summarize this video ({}): the request failed ({err}). \
                 No captions, transcript, chapters or description could be read, \
                 so there is nothing to summarize. Tried: {}.",
                title.as_deref().unwrap_or(&watch_url),
                tried.join("; ")
            ))),
        }
    }

    /// Fetch one timedtext track as json3 text. `None` when the fetch
    /// fails or the transcript is empty.
    async fn fetch_timedtext_track(&self, video_id: &str, track: &CaptionTrack) -> Option<String> {
        let url = timedtext_url(video_id, track);
        let response = fetch_url(&self.client, &url).await.ok()?;
        if !response.status.is_success() {
            return None;
        }
        parse_json3_transcript(&response.body)
            .ok()
            .filter(|text| !text.trim().is_empty())
    }

    /// Best-effort captions from the Invidious public instance (no key).
    /// Returns `(text, language code)`. `None` on any failure — the
    /// caller just moves on to the next fallback. The list endpoint
    /// returns JSON (`{"captions": [{"label", "languageCode", "url"}]}`);
    /// a track fetch returns WebVTT.
    async fn fetch_invidious_captions(
        &self,
        video_id: &str,
        preferred: Option<&str>,
    ) -> Option<(String, String)> {
        let list_url = format!("{INVIDIOUS_INSTANCE}/api/v1/captions/{video_id}");
        if let Ok(list) = fetch_url(&self.client, &list_url).await {
            if list.status.is_success() {
                if let Ok(value) = serde_json::from_str::<Value>(&list.body) {
                    if let Some(captions) = value.get("captions").and_then(Value::as_array) {
                        let mut candidates: Vec<(String, String)> = captions
                            .iter()
                            .filter_map(|caption| {
                                let lang = caption.get("languageCode")?.as_str()?.to_string();
                                let url = caption.get("url")?.as_str()?.to_string();
                                Some((lang, url))
                            })
                            .collect();
                        candidates.sort_by_key(|(lang, _)| {
                            if Some(lang.as_str()) == preferred {
                                0
                            } else if lang == "en" {
                                1
                            } else {
                                2
                            }
                        });
                        for (lang, url) in candidates {
                            let full = if url.starts_with("http") {
                                url
                            } else {
                                format!("{INVIDIOUS_INSTANCE}{url}")
                            };
                            if let Ok(response) = fetch_url(&self.client, &full).await {
                                if response.status.is_success() {
                                    let text = parse_webvtt(&response.body);
                                    if !text.trim().is_empty() {
                                        return Some((text, lang));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        // Direct track fetch without listing first.
        let mut langs = vec![preferred.unwrap_or("en")];
        if preferred != Some("en") {
            langs.push("en");
        }
        for lang in langs {
            let url = format!("{INVIDIOUS_INSTANCE}/api/v1/captions/{video_id}?lang={lang}");
            if let Ok(response) = fetch_url(&self.client, &url).await {
                if response.status.is_success() {
                    let text = parse_webvtt(&response.body);
                    if !text.trim().is_empty() {
                        return Some((text, lang.to_string()));
                    }
                }
            }
        }
        None
    }

    /// Transcribe a video's audio with OpenAI Whisper, via yt-dlp.
    /// Prerequisites are checked before any download, so a machine
    /// without them skips instantly. The audio is sent to OpenAI
    /// (api.openai.com) only in this step, using the user's own
    /// `OPENAI_API_KEY` from the environment; no key is ever stored,
    /// logged, or sent anywhere else. The downloaded audio is deleted
    /// afterwards in all cases.
    async fn transcribe_audio(&self, video_id: &str) -> TranscribeResult {
        if !helper_available("yt-dlp").await {
            return TranscribeResult::Unavailable(
                "audio transcription needs yt-dlp, which is not installed \
                 (https://github.com/yt-dlp/yt-dlp)"
                    .to_string(),
            );
        }
        let api_key = match std::env::var("OPENAI_API_KEY") {
            Ok(key) if !key.trim().is_empty() => key,
            _ => {
                return TranscribeResult::Unavailable(
                    "audio transcription needs OPENAI_API_KEY set in the environment".to_string(),
                );
            }
        };
        let dir =
            std::env::temp_dir().join(format!("r3v-summarize-{video_id}-{}", std::process::id()));
        if tokio::fs::create_dir_all(&dir).await.is_err() {
            return TranscribeResult::Failed(
                "could not create a temp dir for the audio".to_string(),
            );
        }
        let cleanup = |dir: &std::path::Path| {
            let _ = std::fs::remove_dir_all(dir);
        };
        let watch_url = format!("https://www.youtube.com/watch?v={video_id}");
        let template = format!("{}/audio.%(ext)s", dir.to_string_lossy());
        let download = run_helper(
            "yt-dlp",
            &[
                "-f".to_string(),
                "bestaudio".to_string(),
                "--max-filesize".to_string(),
                format!("{MAX_AUDIO_DOWNLOAD_MB}M"),
                "--no-playlist".to_string(),
                "--quiet".to_string(),
                "--no-warnings".to_string(),
                "-o".to_string(),
                template,
                watch_url,
            ],
            AUDIO_DOWNLOAD_TIMEOUT,
        )
        .await;
        let mut audio_path = match download {
            Ok(output) if output.status.success() => match find_downloaded_audio(&dir) {
                Some(path) => path,
                None => {
                    cleanup(&dir);
                    return TranscribeResult::Failed(
                        "yt-dlp finished but left no audio file".to_string(),
                    );
                }
            },
            Ok(output) => {
                cleanup(&dir);
                let stderr = collapse_whitespace(&String::from_utf8_lossy(&output.stderr));
                return TranscribeResult::Failed(format!(
                    "yt-dlp could not download the audio (exit {}): {}",
                    output.status,
                    stderr.chars().take(300).collect::<String>()
                ));
            }
            Err(err) => {
                cleanup(&dir);
                return TranscribeResult::Failed(format!("yt-dlp failed: {err}"));
            }
        };
        // Whisper caps files at 25 MB: compress with ffmpeg when the
        // download is bigger, if ffmpeg exists.
        if let Ok(size) = std::fs::metadata(&audio_path).map(|meta| meta.len()) {
            if size > MAX_AUDIO_FILE_BYTES as u64 {
                if helper_available("ffmpeg").await {
                    let compressed = dir.join("audio-small.mp3");
                    let converted = run_helper(
                        "ffmpeg",
                        &[
                            "-y".into(),
                            "-i".into(),
                            audio_path.to_string_lossy().into_owned(),
                            "-vn".into(),
                            "-c:a".into(),
                            "libmp3lame".into(),
                            "-b:a".into(),
                            "64k".into(),
                            compressed.to_string_lossy().into_owned(),
                        ],
                        Duration::from_secs(120),
                    )
                    .await;
                    match converted {
                        Ok(output) if output.status.success() => {
                            let _ = std::fs::remove_file(&audio_path);
                            audio_path = compressed;
                        }
                        _ => {
                            cleanup(&dir);
                            return TranscribeResult::Failed(format!(
                                "audio is {} MB, over Whisper's 25 MB limit, and ffmpeg could not compress it",
                                size / (1024 * 1024)
                            ));
                        }
                    }
                } else {
                    cleanup(&dir);
                    return TranscribeResult::Failed(format!(
                        "audio is {} MB, over Whisper's 25 MB limit, and ffmpeg is not installed to compress it",
                        size / (1024 * 1024)
                    ));
                }
            }
        }
        let audio_bytes = match std::fs::read(&audio_path) {
            Ok(bytes) => bytes,
            Err(err) => {
                cleanup(&dir);
                return TranscribeResult::Failed(format!(
                    "could not read the downloaded audio: {err}"
                ));
            }
        };
        let filename = audio_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "audio.mp3".to_string());
        let boundary = format!(
            "----r3v-summarize-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        );
        let body = build_whisper_multipart(&boundary, &filename, &audio_bytes);
        // A fresh client: the shared one caps every request at 30s, and a
        // Whisper transcription of a long audio can take minutes.
        let whisper_client = reqwest::Client::builder()
            .timeout(TRANSCRIBE_TIMEOUT)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let response = whisper_client
            .post(WHISPER_API_URL)
            .header("Authorization", format!("Bearer {api_key}"))
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body)
            .send()
            .await;
        cleanup(&dir);
        match response {
            Ok(response) => {
                let status = response.status();
                let text = response.text().await.unwrap_or_default();
                if !status.is_success() {
                    return TranscribeResult::Failed(format!(
                        "Whisper API returned HTTP {status}: {}",
                        text.chars().take(300).collect::<String>()
                    ));
                }
                match serde_json::from_str::<Value>(&text).ok().and_then(|value| {
                    value
                        .get("text")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                }) {
                    Some(transcript) if !transcript.trim().is_empty() => {
                        TranscribeResult::Transcribed(transcript)
                    }
                    _ => TranscribeResult::Failed(
                        "Whisper API returned no transcript text".to_string(),
                    ),
                }
            }
            Err(err) => TranscribeResult::Failed(format!("Whisper API request failed: {err}")),
        }
    }

    /// A client for WayinVideo API calls: each individual submit/poll
    /// request is quick (the long wait is the polling loop, not one
    /// request), so a 60s per-request timeout is enough. The Wayin
    /// base URL is a fixed constant, not user input, so no SSRF guard
    /// is needed here.
    fn wayin_client() -> reqwest::Client {
        reqwest::Client::builder()
            .timeout(WAYIN_REQUEST_TIMEOUT)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    }

    /// One WayinVideo API call. Returns the HTTP status and the raw
    /// body so the caller can classify failures (403 = bad key,
    /// 400 + "insufficient" = no API Units, 429 = rate limit).
    /// The key is passed in from the environment at the call site and
    /// is never stored or logged.
    async fn wayin_call(
        client: &reqwest::Client,
        api_key: &str,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<(reqwest::StatusCode, String)> {
        let url = format!("{WAYIN_API_BASE}{path}");
        let mut request = client
            .request(
                method
                    .parse()
                    .map_err(|_| anyhow::anyhow!("summarize: bad Wayin HTTP method"))?,
                &url,
            )
            .header("Authorization", format!("Bearer {api_key}"))
            .header("x-wayinvideo-api-version", "v2");
        if let Some(body) = body {
            request = request
                .header("Content-Type", "application/json")
                .json(&body);
        }
        let response = request
            .send()
            .await
            .with_context(|| format!("summarize: WayinVideo request to {path} failed"))?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        Ok((status, text))
    }

    /// Submit one Wayin task (`kind` is `transcripts` or `summaries`)
    /// and poll its results endpoint until it succeeds, fails, or the
    /// caller-supplied timeout (applied by the caller via
    /// `tokio::time::timeout`) fires. Returns the parsed transcript or
    /// summary text plus the reported `cost_usage`, or a `Failed`
    /// reason. One submit attempt only — a 400/403/429 is reported,
    /// never retried in a loop.
    async fn wayin_run_task(
        &self,
        api_key: &str,
        kind: &str,
        video_url: &str,
        language: Option<&str>,
    ) -> Result<(String, Option<f64>), String> {
        let client = Self::wayin_client();
        let mut submit_body = json!({ "video_url": video_url });
        if let Some(language) = language.filter(|language| !language.is_empty()) {
            submit_body["target_lang"] = json!(language);
        }
        let (status, body) = Self::wayin_call(
            &client,
            api_key,
            "POST",
            &format!("/{kind}"),
            Some(submit_body),
        )
        .await
        .map_err(|err| format!("WayinVideo {kind} request failed: {err}"))?;
        if !status.is_success() {
            let reason = classify_wayin_error(status, &body);
            let detail = collapse_whitespace(&body)
                .chars()
                .take(200)
                .collect::<String>();
            return Err(if detail.is_empty() {
                format!("{reason} (HTTP {status})")
            } else {
                format!("{reason} (HTTP {status}): {detail}")
            });
        }
        let Some(task_id) = parse_wayin_task_id(&body) else {
            return Err(format!(
                "WayinVideo accepted the {kind} task but returned no task id"
            ));
        };
        loop {
            tokio::time::sleep(WAYIN_POLL_INTERVAL).await;
            let (status, body) = Self::wayin_call(
                &client,
                api_key,
                "GET",
                &format!("/{kind}/results/{task_id}"),
                None,
            )
            .await
            .map_err(|err| format!("WayinVideo {kind} poll failed: {err}"))?;
            if !status.is_success() {
                let reason = classify_wayin_error(status, &body);
                return Err(format!("{reason} (HTTP {status}) while polling"));
            }
            let (task_status, error, _cost) = parse_wayin_status(&body);
            match task_status.as_str() {
                "SUCCEEDED" => {
                    let parsed = if kind == "transcripts" {
                        parse_wayin_transcript(&body)
                    } else {
                        parse_wayin_summary(&body)
                    };
                    return parsed.ok_or_else(|| {
                        format!("WayinVideo {kind} task succeeded but returned no content")
                    });
                }
                "FAILED" => {
                    return Err(format!(
                        "WayinVideo {kind} task failed{}",
                        error
                            .map(|message| format!(": {message}"))
                            .unwrap_or_default()
                    ));
                }
                // CREATED / QUEUED / ONGOING / UNKNOWN: keep polling.
                _ => continue,
            }
        }
    }

    /// WayinVideo for one video URL: transcribe first (the transcript
    /// is what the agent summarizes from, like every other path), and
    /// fall back to Wayin's own AI summary when the transcript task
    /// fails or returns nothing. The key comes from `WAYIN_API_KEY`
    /// in the environment only — never stored, never logged. When the
    /// key is not set the step is skipped instantly with the reason,
    /// before any request is made.
    async fn wayin_transcribe(&self, video_url: &str, language: Option<&str>) -> WayinResult {
        let api_key = match std::env::var("WAYIN_API_KEY") {
            Ok(key) if !key.trim().is_empty() => key,
            _ => {
                return WayinResult::Unavailable(
                    "WayinVideo needs WAYIN_API_KEY set in the environment".to_string(),
                );
            }
        };
        match self
            .wayin_run_task(&api_key, "transcripts", video_url, language)
            .await
        {
            Ok((text, cost)) => WayinResult::Transcript(text, cost),
            Err(transcript_error) => {
                // The transcript is preferred, but a Wayin summary is
                // still real spoken-content coverage — try it before
                // giving up on Wayin entirely.
                match self
                    .wayin_run_task(&api_key, "summaries", video_url, language)
                    .await
                {
                    Ok((text, cost)) => WayinResult::Summary(text, cost),
                    Err(summary_error) => WayinResult::Failed(format!(
                        "WayinVideo transcript failed ({transcript_error}); WayinVideo summary also failed ({summary_error})"
                    )),
                }
            }
        }
    }

    /// Short-form / social video links (Instagram/Facebook reels,
    /// TikTok, Vimeo, …): there are no captions to try, so WayinVideo
    /// is the primary transcription path. When `WAYIN_API_KEY` is not
    /// set this reports honestly instead of falling through to the
    /// page path — a reel page is a JavaScript shell with no readable
    /// text, so the page path would return nothing useful.
    async fn summarize_wayin_video(
        &self,
        url: &str,
        detail: &str,
        budget: usize,
        language: Option<&str>,
    ) -> Result<ToolOutput> {
        let mut tried: Vec<String> = Vec::new();
        match tokio::time::timeout(WAYIN_TIMEOUT, self.wayin_transcribe(url, language)).await {
            Ok(WayinResult::Transcript(text, cost)) => {
                let note = format!(
                    "Transcribed by WayinVideo from the video's audio — no captions were needed. \
                     Machine transcription may contain errors, and speaker labels are WayinVideo's \
                     diarization. This used WayinVideo API Units (1 per minute of video, rounded up){}.",
                    cost.map(|cost| format!(" — this task reported {cost} units"))
                        .unwrap_or_default()
                );
                return Ok(ToolOutput::new(render_output(
                    None,
                    url,
                    "video",
                    language,
                    "wayin-transcript",
                    Some(&note),
                    &text,
                    budget,
                    detail,
                )));
            }
            Ok(WayinResult::Summary(text, cost)) => {
                let note = format!(
                    "WayinVideo's AI summary of the video — not a transcript. Summarize from what is written here; do not invent spoken content beyond it. \
                     This used WayinVideo API Units (1 per minute of video, rounded up){}.",
                    cost.map(|cost| format!(" — this task reported {cost} units"))
                        .unwrap_or_default()
                );
                return Ok(ToolOutput::new(render_output(
                    None,
                    url,
                    "video",
                    language,
                    "wayin-summary",
                    Some(&note),
                    &text,
                    budget,
                    detail,
                )));
            }
            Ok(WayinResult::Unavailable(reason)) => tried.push(reason),
            Ok(WayinResult::Failed(reason)) => tried.push(reason),
            Err(_) => tried.push(format!(
                "WayinVideo timed out after {}s",
                WAYIN_TIMEOUT.as_secs()
            )),
        }
        Ok(ToolOutput::new(format!(
            "Could not summarize this video ({url}): it is a short-form/social video link, and the only transcription path for it is WayinVideo. {}. \
             Set WAYIN_API_KEY in the environment (from the WayinVideo API dashboard) and try again.",
            tried.join("; ")
        )))
    }

    async fn summarize_github(
        &self,
        target: &GithubTarget,
        original_url: &str,
        detail: &str,
        budget: usize,
    ) -> Result<ToolOutput> {
        // 1. Repo metadata — everything else hangs off this.
        let repo_url = format!(
            "{GITHUB_API}/repos/{}/{}",
            encode_path(&target.owner),
            encode_path(&target.repo)
        );
        let meta = match fetch_api(&self.client, &repo_url).await {
            Ok(response) if response.status.is_success() => {
                match serde_json::from_str::<Value>(&response.body)
                    .ok()
                    .and_then(|value: Value| parse_repo_meta(&value))
                {
                    Some(meta) => meta,
                    None => {
                        return self
                            .summarize_github_html_fallback(
                                &target.owner,
                                &target.repo,
                                "GitHub's reply could not be read",
                            )
                            .await;
                    }
                }
            }
            Ok(response) if response.status == reqwest::StatusCode::NOT_FOUND => {
                return Ok(ToolOutput::new(format!(
                    "Could not summarize {}/{}: GitHub returned 404. The repo may \
                     be private or may not exist. Private repos cannot be \
                     summarized without an access token, and this tool does not \
                     use one — it only reads public repos.",
                    target.owner, target.repo
                )));
            }
            Ok(response) => {
                if let Some(message) = rate_limit_message(
                    response.status,
                    response.rate_remaining,
                    response.rate_reset,
                    now_epoch_secs(),
                ) {
                    return Ok(ToolOutput::new(message));
                }
                return self
                    .summarize_github_html_fallback(
                        &target.owner,
                        &target.repo,
                        &format!("the GitHub API returned HTTP {}", response.status),
                    )
                    .await;
            }
            Err(err) => {
                return self
                    .summarize_github_html_fallback(
                        &target.owner,
                        &target.repo,
                        &format!("the GitHub API request failed ({err})"),
                    )
                    .await;
            }
        };

        // 2. Which branch and path? The URL's branch is honoured, otherwise
        // the repo's default branch.
        let (branch, path) = match target.kind {
            GithubTargetKind::Repo => (meta.default_branch.clone(), String::new()),
            GithubTargetKind::Dir | GithubTargetKind::File => {
                match self.resolve_github_branch(target).await {
                    Ok(resolved) => resolved,
                    Err(err) => return Ok(ToolOutput::new(err.to_string())),
                }
            }
        };

        // 3a. A single file: size and type checks first, then its content.
        if target.kind == GithubTargetKind::File {
            return self
                .summarize_github_file(
                    &target.owner,
                    &target.repo,
                    &meta,
                    &branch,
                    &path,
                    detail,
                    budget,
                )
                .await;
        }

        // 3b. A repo or a directory: languages, tree, README, key files.
        let languages = match fetch_api(&self.client, &format!("{repo_url}/languages")).await {
            Ok(response) if response.status.is_success() => {
                serde_json::from_str::<Value>(&response.body)
                    .map(|value| top_languages(&value, 5))
                    .unwrap_or_default()
            }
            _ => Vec::new(),
        };

        let prefix = if path.is_empty() {
            String::new()
        } else {
            format!("{}/", path)
        };
        let tree_url = format!(
            "{repo_url}/git/trees/{}?recursive=1",
            url::form_urlencoded::byte_serialize(branch.as_bytes()).collect::<String>()
        );
        let mut tree_note: Option<String> = None;
        let mut entries: Option<(Vec<TreeEntry>, usize)> = None;
        match fetch_api(&self.client, &tree_url).await {
            Ok(response) if response.status.is_success() => {
                let value: Value = serde_json::from_str(&response.body).unwrap_or(Value::Null);
                let (all, truncated) = parse_tree(&value);
                let scoped: Vec<TreeEntry> = all
                    .into_iter()
                    .filter(|entry| entry.path == path || entry.path.starts_with(&prefix))
                    .collect();
                let (kept, dropped, total) = filter_tree(scoped);
                if truncated {
                    tree_note = Some(
                        "GitHub truncated the file tree (very large repo) — the \
                         listing below is partial."
                            .to_string(),
                    );
                } else if dropped > 0 {
                    tree_note = Some(format!(
                        "{dropped} vendored/generated entries were left out of the listing."
                    ));
                }
                entries = Some((kept, total));
            }
            Ok(response) => {
                if let Some(message) = rate_limit_message(
                    response.status,
                    response.rate_remaining,
                    response.rate_reset,
                    now_epoch_secs(),
                ) {
                    return Ok(ToolOutput::new(message));
                }
                tree_note = Some(format!(
                    "The file tree could not be loaded (GitHub API returned HTTP {}), \
                     so no tree or key files are included.",
                    response.status
                ));
            }
            Err(err) => {
                tree_note = Some(format!(
                    "The file tree could not be loaded ({err}), so no tree or key \
                     files are included."
                ));
            }
        }

        let mut text = String::new();
        text.push_str(&format!("Repository: {}\n", meta.full_name));
        if let Some(description) = &meta.description {
            text.push_str(&format!("Description: {description}\n"));
        }
        text.push_str(&format!(
            "Stars: {}   Forks: {}\nBranch summarized: {branch}\n",
            meta.stars, meta.forks
        ));
        if !languages.is_empty() {
            let parts: Vec<String> = languages
                .iter()
                .map(|(name, share)| format!("{name} {:.0}%", share * 100.0))
                .collect();
            text.push_str(&format!("Languages: {}\n", parts.join(", ")));
        }
        if target.kind == GithubTargetKind::Dir {
            text.push_str(&format!("Directory: {}\n", path));
        }

        text.push_str("\n## File tree\n");
        match &entries {
            Some((kept, total)) => {
                text.push_str(&render_tree(kept, &prefix, *total));
            }
            None => text.push_str("(not available)\n"),
        }

        // README: from the tree when we have one, otherwise from a listing
        // of the directory itself.
        text.push_str("\n## README\n");
        let mut readme_text: Option<String> = None;
        if let Some((kept, _)) = &entries {
            if let Some(readme) = find_readme(kept, &prefix) {
                readme_text = self
                    .fetch_github_raw(&target.owner, &target.repo, &branch, &readme.path)
                    .await;
            }
        }
        if readme_text.is_none() {
            readme_text = self
                .fetch_readme_via_contents(&target.owner, &target.repo, &branch, &path)
                .await;
        }
        match readme_text {
            Some(readme) if !readme.trim().is_empty() => text.push_str(&readme),
            _ => text.push_str("(no README found here)\n"),
        }

        text.push_str("\n## Key files\n");
        match &entries {
            Some((kept, _)) => {
                let picked = select_key_files(kept, &prefix);
                if picked.is_empty() {
                    text.push_str("(no manifest, entry point or CI file found here)\n");
                }
                let mut failed = 0;
                for entry in &picked {
                    match self
                        .fetch_github_raw(&target.owner, &target.repo, &branch, &entry.path)
                        .await
                    {
                        Some(content) => {
                            let mut content = content;
                            if content.chars().count() > MAX_KEY_FILE_CHARS {
                                content = content.chars().take(MAX_KEY_FILE_CHARS).collect();
                                content.push_str("\n[…truncated…]");
                            }
                            text.push_str(&format!(
                                "\n### {} ({} bytes)\n{content}\n",
                                entry.path, entry.size
                            ));
                        }
                        None => failed += 1,
                    }
                }
                if failed > 0 {
                    text.push_str(&format!("\n({failed} key file(s) could not be fetched)\n"));
                }
            }
            None => text.push_str("(not available — no file tree)\n"),
        }

        let title = if target.kind == GithubTargetKind::Dir {
            format!("{} (directory {path})", meta.full_name)
        } else {
            meta.full_name.clone()
        };
        let content_type = if target.kind == GithubTargetKind::Dir {
            "repo-dir"
        } else {
            "repo"
        };
        Ok(ToolOutput::new(render_output(
            Some(&title),
            original_url,
            content_type,
            meta.language.as_deref(),
            "github-api",
            tree_note.as_deref(),
            &text,
            budget,
            detail,
        )))
    }

    /// Summarize one file from a `/blob/` URL: size and binary checks,
    /// then the file's content, chunked.
    async fn summarize_github_file(
        &self,
        owner: &str,
        repo: &str,
        meta: &RepoMeta,
        branch: &str,
        path: &str,
        detail: &str,
        budget: usize,
    ) -> Result<ToolOutput> {
        if is_binary_path(path) {
            return Ok(ToolOutput::new(format!(
                "Could not summarize {path} in {owner}/{repo}: it looks like a \
                 binary file, and text cannot be extracted from it."
            )));
        }
        let contents = match self.github_contents(owner, repo, branch, path).await {
            Ok(response) if response.status.is_success() => response,
            Ok(response) => {
                if let Some(message) = rate_limit_message(
                    response.status,
                    response.rate_remaining,
                    response.rate_reset,
                    now_epoch_secs(),
                ) {
                    return Ok(ToolOutput::new(message));
                }
                return Ok(ToolOutput::new(format!(
                    "Could not read {path} in {owner}/{repo}: GitHub returned HTTP {}.",
                    response.status
                )));
            }
            Err(err) => {
                return Ok(ToolOutput::new(format!(
                    "Could not read {path} in {owner}/{repo}: the request failed ({err})."
                )));
            }
        };
        // A /blob/ URL that actually points at a directory answers with a
        // JSON array instead of a file object — point at the directory URL
        // rather than failing.
        if contents.body.trim_start().starts_with('[') {
            return Ok(ToolOutput::new(format!(
                "{path} in {owner}/{repo} is a directory, not a file. Use the \
                 /tree/{branch}/{path} URL to summarize it as a directory."
            )));
        }
        let value: Value = serde_json::from_str(&contents.body).unwrap_or(Value::Null);
        let size = value.get("size").and_then(Value::as_u64).unwrap_or(0);
        if size > MAX_REPO_FILE_BYTES as u64 {
            return Ok(ToolOutput::new(format!(
                "Could not summarize {path} in {owner}/{repo}: it is {size} bytes, \
                 over the {}-byte per-file cap.",
                MAX_REPO_FILE_BYTES
            )));
        }
        let download_url = value
            .get("download_url")
            .and_then(Value::as_str)
            .map(str::to_string);
        let text = match download_url {
            Some(url) => match fetch_url(&self.client, &url).await {
                Ok(page) if page.status.is_success() => page.body,
                Ok(page) => {
                    return Ok(ToolOutput::new(format!(
                        "Could not read {path} in {owner}/{repo}: GitHub returned \
                         HTTP {} for the file content.",
                        page.status
                    )));
                }
                Err(err) => {
                    return Ok(ToolOutput::new(format!(
                        "Could not read {path} in {owner}/{repo}: the request \
                         failed ({err})."
                    )));
                }
            },
            None => {
                return Ok(ToolOutput::new(format!(
                    "Could not read {path} in {owner}/{repo}: GitHub did not give \
                     a download link for the file."
                )));
            }
        };
        if text.trim().is_empty() {
            return Ok(ToolOutput::new(format!(
                "{path} in {owner}/{repo} is empty, so there is nothing to summarize."
            )));
        }
        Ok(ToolOutput::new(render_output(
            Some(&format!("{}/{}", meta.full_name, path)),
            &format!("https://github.com/{owner}/{repo}/blob/{branch}/{path}"),
            "repo-file",
            language_for_path(path),
            "github-api",
            None,
            &text,
            budget,
            detail,
        )))
    }

    /// Summarize a GitHub gist: description, owner, file list and each
    /// file's content, included in file-name order until the detail budget
    /// runs out, with a note about anything left out, truncated or skipped.
    async fn summarize_gist(
        &self,
        target: &GistTarget,
        original_url: &str,
        detail: &str,
        budget: usize,
    ) -> Result<ToolOutput> {
        let mut api_url = format!("{GITHUB_API}/gists/{}", encode_path(&target.id));
        if let Some(revision) = &target.revision {
            api_url.push('/');
            api_url.push_str(&encode_path(revision));
        }
        let page_url = format!("https://gist.github.com/{}", target.id);
        let response = match fetch_api(&self.client, &api_url).await {
            Ok(response) => response,
            Err(err) => {
                return self
                    .summarize_gist_html_fallback(
                        &page_url,
                        &format!("the GitHub API request failed ({err})"),
                    )
                    .await;
            }
        };
        if response.status == reqwest::StatusCode::NOT_FOUND {
            return Ok(ToolOutput::new(format!(
                "Could not summarize this gist ({}): GitHub returned 404. The gist \
                 may be private or may not exist. Private gists cannot be \
                 summarized without an access token, and this tool does not \
                 use one — it only reads public gists.",
                target.id
            )));
        }
        if !response.status.is_success() {
            if let Some(message) = rate_limit_message(
                response.status,
                response.rate_remaining,
                response.rate_reset,
                now_epoch_secs(),
            ) {
                return Ok(ToolOutput::new(message));
            }
            return self
                .summarize_gist_html_fallback(
                    &page_url,
                    &format!("the GitHub API returned HTTP {}", response.status),
                )
                .await;
        }
        let value: Value = serde_json::from_str(&response.body).unwrap_or(Value::Null);
        let description = value
            .get("description")
            .and_then(Value::as_str)
            .filter(|description| !description.trim().is_empty())
            .map(str::to_string);
        let owner = value
            .get("owner")
            .and_then(|owner| owner.get("login"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let mut files = parse_gist_files(&value);
        if files.is_empty() {
            return Ok(ToolOutput::new(format!(
                "The gist {} has no files, so there is nothing to summarize.",
                target.id
            )));
        }
        // A #file-… anchor narrows the gist to one file.
        if let Some(slug) = &target.file {
            match files
                .iter()
                .find(|file| gist_file_matches_anchor(&file.filename, slug))
            {
                Some(file) => files = vec![file.clone()],
                None => {
                    let names: Vec<&str> =
                        files.iter().map(|file| file.filename.as_str()).collect();
                    return Ok(ToolOutput::new(format!(
                        "No file in this gist matches #file-{slug}: the gist \
                         contains {}. Open one of those files instead.",
                        names.join(", ")
                    )));
                }
            }
        }

        let mut text = String::new();
        if let Some(description) = &description {
            text.push_str(&format!("Description: {description}\n"));
        }
        text.push_str(&format!(
            "Owner: {}\nFiles: {}\n",
            owner.as_deref().unwrap_or("anonymous"),
            files.len()
        ));
        if let Some(revision) = &target.revision {
            text.push_str(&format!("Revision: {revision}\n"));
        }

        let mut omitted: Vec<String> = Vec::new();
        let mut truncated: Vec<String> = Vec::new();
        let mut skipped: Vec<String> = Vec::new();
        let mut included_languages: Vec<String> = Vec::new();
        for file in &files {
            if text.chars().count() >= budget {
                omitted.push(file.filename.clone());
                continue;
            }
            if is_binary_path(&file.filename) {
                skipped.push(format!("{} (binary file)", file.filename));
                continue;
            }
            if file.size > MAX_REPO_FILE_BYTES as u64 {
                skipped.push(format!(
                    "{} ({} bytes, over the {}-byte per-file cap)",
                    file.filename, file.size, MAX_REPO_FILE_BYTES
                ));
                continue;
            }
            let content = match self.gist_file_content(file).await {
                Some(content) => content,
                None => {
                    skipped.push(format!("{} (could not be fetched)", file.filename));
                    continue;
                }
            };
            if content.trim().is_empty() {
                text.push_str(&format!("\n## {} (empty file)\n", file.filename));
                continue;
            }
            if let Some(language) = &file.language {
                included_languages.push(language.clone());
            }
            let room = budget.saturating_sub(text.chars().count());
            let mut content = content;
            if content.chars().count() > room {
                content = content.chars().take(room).collect();
                content.push_str("\n[…truncated to fit the detail budget…]");
                truncated.push(file.filename.clone());
            }
            text.push_str(&format!(
                "\n## {} ({} bytes)\n{content}\n",
                file.filename, file.size
            ));
        }

        let mut notes: Vec<String> = Vec::new();
        if !omitted.is_empty() {
            notes.push(format!(
                "{} file(s) left out (over the detail budget): {}",
                omitted.len(),
                omitted.join(", ")
            ));
        }
        if !truncated.is_empty() {
            notes.push(format!(
                "truncated to fit the detail budget: {}",
                truncated.join(", ")
            ));
        }
        if !skipped.is_empty() {
            notes.push(format!("skipped: {}", skipped.join("; ")));
        }
        let note = if notes.is_empty() {
            None
        } else {
            Some(notes.join(" "))
        };

        // The most common language among the files actually included.
        let mut language_counts: Vec<(String, usize)> = Vec::new();
        for language in &included_languages {
            if let Some(entry) = language_counts
                .iter_mut()
                .find(|(name, _)| name == language)
            {
                entry.1 += 1;
            } else {
                language_counts.push((language.clone(), 1));
            }
        }
        language_counts.sort_by(|a, b| b.1.cmp(&a.1));
        let language = language_counts.first().map(|(name, _)| name.clone());

        let title = match (&description, &owner) {
            (Some(description), Some(owner)) => {
                format!("{description} (gist by {owner})")
            }
            (Some(description), None) => format!("{description} (gist)"),
            (None, Some(owner)) => format!("Gist {} (by {owner})", target.id),
            (None, None) => format!("Gist {}", target.id),
        };
        Ok(ToolOutput::new(render_output(
            Some(&title),
            original_url,
            "gist",
            language.as_deref(),
            "github-api",
            note.as_deref(),
            &text,
            budget,
            detail,
        )))
    }

    /// One gist file's text: the `content` field of the single-gist API
    /// response when it is present and complete, otherwise the file's
    /// `raw_url` on gist.githubusercontent.com — the same split the repo
    /// code uses (`download_url` there). `None` when neither works.
    async fn gist_file_content(&self, file: &GistFile) -> Option<String> {
        if let Some(content) = &file.content {
            if !file.truncated {
                return Some(content.clone());
            }
        }
        let raw_url = file.raw_url.as_ref()?;
        match fetch_url(&self.client, raw_url).await {
            Ok(page) if page.status.is_success() => Some(page.body),
            _ => None,
        }
    }

    /// Fallback when the Gist API cannot be used: read the plain public
    /// gist page and report what it says, labelled as a fallback, instead
    /// of failing outright.
    async fn summarize_gist_html_fallback(
        &self,
        page_url: &str,
        reason: &str,
    ) -> Result<ToolOutput> {
        match fetch_url(&self.client, page_url).await {
            Ok(page) if page.status.is_success() => {
                let title = extract_title(&page.body)
                    .or_else(|| extract_meta_content(&page.body, "og:title"));
                let description = extract_meta_content(&page.body, "og:description");
                Ok(ToolOutput::new(format!(
                    "The GitHub API could not be used for this gist ({reason}), so \
                     this is only what the public gist page says — no file \
                     contents could be read.\n\nTitle: {}\nDescription: {}\n\nOpen the gist to read it directly: {page_url}",
                    title.as_deref().unwrap_or("(no title)"),
                    description.as_deref().unwrap_or("(no description)")
                )))
            }
            Ok(page) => Ok(ToolOutput::new(format!(
                "Could not summarize this gist: {reason}, and the gist page \
                 itself returned HTTP {}. The gist may be private or may not exist.",
                page.status
            ))),
            Err(err) => Ok(ToolOutput::new(format!(
                "Could not summarize this gist: {reason}, and the gist page \
                 could not be read either ({err})."
            ))),
        }
    }

    /// Fallback when the GitHub API cannot be used for a repo: read the
    /// plain public repo page and report what it says, labelled as a
    /// fallback, instead of failing outright. A 404 here means the repo
    /// page itself is missing — private or non-existent.
    async fn summarize_github_html_fallback(
        &self,
        owner: &str,
        repo: &str,
        reason: &str,
    ) -> Result<ToolOutput> {
        let page_url = format!("https://github.com/{owner}/{repo}");
        match fetch_url(&self.client, &page_url).await {
            Ok(page) if page.status.is_success() => {
                let title = extract_title(&page.body)
                    .or_else(|| extract_meta_content(&page.body, "og:title"));
                let description = extract_meta_content(&page.body, "og:description");
                Ok(ToolOutput::new(format!(
                    "The GitHub API could not be used for {owner}/{repo} ({reason}), \
                     so this is only what the public repo page says — no file \
                     tree, README or file contents could be read.\n\nTitle: {}\nDescription: {}\n\nOpen the repo to read it directly: {page_url}",
                    title.as_deref().unwrap_or("(no title)"),
                    description.as_deref().unwrap_or("(no description)")
                )))
            }
            Ok(page) => Ok(ToolOutput::new(format!(
                "Could not summarize {owner}/{repo}: {reason}, and the repo page \
                 itself returned HTTP {}. The repo may be private or may not exist.",
                page.status
            ))),
            Err(err) => Ok(ToolOutput::new(format!(
                "Could not summarize {owner}/{repo}: {reason}, and the repo page \
                 could not be read either ({err})."
            ))),
        }
    }

    /// One GitHub API `/contents/<path>?ref=<branch>` call. `path` may be
    /// empty (root listing). The response is returned even on non-2xx so
    /// the caller can tell 404 from a rate-limit rejection.
    async fn github_contents(
        &self,
        owner: &str,
        repo: &str,
        branch: &str,
        path: &str,
    ) -> Result<ApiResponse> {
        let mut url = format!(
            "{GITHUB_API}/repos/{}/{}/contents",
            encode_path(owner),
            encode_path(repo)
        );
        if !path.is_empty() {
            url.push('/');
            url.push_str(&encode_path(path));
        }
        url.push_str("?ref=");
        url.push_str(&url::form_urlencoded::byte_serialize(branch.as_bytes()).collect::<String>());
        fetch_api(&self.client, &url).await
    }

    /// Resolve the branch + path of a `/tree/` or `/blob/` URL: try the
    /// longest branch candidate first, asking the contents API whether
    /// that (branch, path) exists. A rate-limit rejection stops the search
    /// immediately instead of burning the remaining quota on more tries.
    async fn resolve_github_branch(&self, target: &GithubTarget) -> Result<(String, String)> {
        for (branch, path) in split_branch_candidates(&target.rest) {
            let response = self
                .github_contents(&target.owner, &target.repo, &branch, &path)
                .await?;
            if response.status.is_success() {
                return Ok((branch, path));
            }
            if let Some(message) = rate_limit_message(
                response.status,
                response.rate_remaining,
                response.rate_reset,
                now_epoch_secs(),
            ) {
                bail!("{message}");
            }
            if response.status != reqwest::StatusCode::NOT_FOUND {
                bail!(
                    "GitHub API returned HTTP {} while resolving the branch/path \
                     of {}/{}.",
                    response.status,
                    target.owner,
                    target.repo
                );
            }
        }
        bail!(
            "Could not find that branch or path in {}/{}: none of the branch \
             names in the URL matched a real branch. Check the branch name and \
             the path and try again.",
            target.owner,
            target.repo
        );
    }

    /// Fetch one file's raw text from raw.githubusercontent.com. `None`
    /// when it cannot be fetched — the caller notes it and moves on.
    async fn fetch_github_raw(
        &self,
        owner: &str,
        repo: &str,
        branch: &str,
        path: &str,
    ) -> Option<String> {
        let url = format!(
            "{GITHUB_RAW}/{}/{}/{}/{}",
            encode_path(owner),
            encode_path(repo),
            encode_path(branch),
            encode_path(path)
        );
        match fetch_url(&self.client, &url).await {
            Ok(page) if page.status.is_success() => Some(page.body),
            _ => None,
        }
    }

    /// Find a README by listing one directory through the contents API
    /// (used when the recursive tree could not be loaded) and fetch it.
    async fn fetch_readme_via_contents(
        &self,
        owner: &str,
        repo: &str,
        branch: &str,
        path: &str,
    ) -> Option<String> {
        let response = self.github_contents(owner, repo, branch, path).await.ok()?;
        if !response.status.is_success() {
            return None;
        }
        let value: Value = serde_json::from_str(&response.body).ok()?;
        let items = value.as_array()?;
        for item in items {
            let name = item.get("name").and_then(Value::as_str)?;
            if item.get("type").and_then(Value::as_str) != Some("file") {
                continue;
            }
            let lower = name.to_ascii_lowercase();
            if lower.split('.').next().unwrap_or("") != "readme" {
                continue;
            }
            let download_url = item.get("download_url").and_then(Value::as_str)?;
            if let Ok(page) = fetch_url(&self.client, download_url).await {
                if page.status.is_success() {
                    return Some(page.body);
                }
            }
        }
        None
    }
}

/// Programming language guessed from a file path's extension, for the
/// `Language:` line of a single-file summary. `None` when unknown.
fn language_for_path(path: &str) -> Option<&'static str> {
    let ext = path.rsplit('.').next()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "rs" => "Rust",
        "py" => "Python",
        "js" | "mjs" | "cjs" => "JavaScript",
        "ts" | "mts" | "cts" => "TypeScript",
        "go" => "Go",
        "rb" => "Ruby",
        "java" => "Java",
        "c" => "C",
        "h" => "C/C++ header",
        "cpp" | "cc" | "cxx" => "C++",
        "cs" => "C#",
        "php" => "PHP",
        "swift" => "Swift",
        "kt" | "kts" => "Kotlin",
        "lua" => "Lua",
        "sh" | "bash" => "Shell",
        "html" | "htm" => "HTML",
        "css" => "CSS",
        "md" | "markdown" => "Markdown",
        "json" => "JSON",
        "toml" => "TOML",
        "yaml" | "yml" => "YAML",
        "xml" => "XML",
        "sql" => "SQL",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_video_ids() {
        assert_eq!(
            extract_video_id("https://www.youtube.com/watch?v=dQw4w9WgXcQ"),
            Some("dQw4w9WgXcQ".to_string())
        );
        assert_eq!(
            extract_video_id("https://youtu.be/dQw4w9WgXcQ?t=42"),
            Some("dQw4w9WgXcQ".to_string())
        );
        assert_eq!(
            extract_video_id("https://www.youtube.com/shorts/dQw4w9WgXcQ"),
            Some("dQw4w9WgXcQ".to_string())
        );
        assert_eq!(
            extract_video_id("https://www.youtube.com/embed/dQw4w9WgXcQ"),
            Some("dQw4w9WgXcQ".to_string())
        );
        assert_eq!(
            extract_video_id("https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=PL123"),
            Some("dQw4w9WgXcQ".to_string())
        );
        assert_eq!(extract_video_id("https://vimeo.com/123456"), None);
        assert_eq!(extract_video_id("https://example.com/article"), None);
    }

    #[test]
    fn parses_track_list() {
        let xml = r#"<transcript_list docid="123"><track id="0" name="" lang_code="en" lang_translated="English" kind="asr"/><track id="1" name="" lang_code="fr" lang_translated="French"/><track id="2" name="English (auto)" lang_code="en" lang_translated="English"/></transcript_list>"#;
        let tracks = parse_track_list(xml);
        assert_eq!(tracks.len(), 3);
        assert!(tracks[0].auto_generated);
        assert!(!tracks[1].auto_generated);
        // Preference order: requested language first, then English
        // (manual before auto), then any manual, then auto in any
        // language. With no preference, English auto beats French manual,
        // matching the old pick_track priority.
        let ordered = ordered_tracks(&tracks, None);
        assert_eq!(ordered[0].lang_code, "en");
        assert!(ordered[0].auto_generated);
        assert_eq!(ordered[2].lang_code, "fr");
        assert!(!ordered[2].auto_generated);
        let ordered_en = ordered_tracks(&tracks, Some("en"));
        assert_eq!(ordered_en[0].lang_code, "en");
        assert!(ordered_en[0].auto_generated);
    }

    #[test]
    fn parses_json3_transcript() {
        let json = r#"{"events":[{"tStartMs":0,"segs":[{"utf8":"Hello "},{"utf8":"world"}]},{"tStartMs":1000,"segs":[{"utf8":"Second line."}]}]}"#;
        assert_eq!(
            parse_json3_transcript(json).unwrap(),
            "Hello world Second line."
        );
    }

    #[test]
    fn chunks_split_at_line_breaks() {
        let text = "first line\nsecond line\nthird line";
        let chunks = chunk_text(text, 12);
        assert!(chunks.len() >= 2);
        assert!(chunks.concat().contains("first line"));
        assert!(chunks.concat().contains("third line"));
    }

    #[test]
    fn detail_budgets() {
        assert_eq!(detail_budget("short").unwrap(), 6_000);
        assert_eq!(detail_budget("medium").unwrap(), 12_000);
        assert_eq!(detail_budget("detailed").unwrap(), 25_000);
        assert!(detail_budget("huge").is_err());
    }

    #[test]
    fn decodes_entities() {
        assert_eq!(
            decode_entities("Tom &amp; Jerry &lt;3 &#39;hi&#39;"),
            "Tom & Jerry <3 'hi'"
        );
    }

    #[test]
    fn extracts_meta_description() {
        let html = r#"<html><head><meta property="og:description" content="A &amp; B video"></head></html>"#;
        assert_eq!(
            extract_meta_content(html, "og:description").as_deref(),
            Some("A & B video")
        );
    }

    #[test]
    fn parses_github_urls() {
        let root = parse_github_url("https://github.com/R3vll/R3v-code").unwrap();
        assert_eq!(root.owner, "R3vll");
        assert_eq!(root.repo, "R3v-code");
        assert_eq!(root.kind, GithubTargetKind::Repo);
        assert!(root.rest.is_empty());

        let dir =
            parse_github_url("https://github.com/R3vll/R3v-code/tree/main/src/r3v_code_app_core")
                .unwrap();
        assert_eq!(dir.kind, GithubTargetKind::Dir);
        assert_eq!(
            dir.rest,
            vec![
                "main".to_string(),
                "src".to_string(),
                "r3v_code_app_core".to_string()
            ]
        );

        let file =
            parse_github_url("https://github.com/dragonked2/alphacode/blob/v1.1.38/Cargo.toml")
                .unwrap();
        assert_eq!(file.kind, GithubTargetKind::File);
        assert_eq!(
            file.rest,
            vec!["v1.1.38".to_string(), "Cargo.toml".to_string()]
        );

        // Trailing .git and www host are accepted.
        let git = parse_github_url("https://www.github.com/octocat/Hello-World.git").unwrap();
        assert_eq!(git.repo, "Hello-World");

        // Issue, PR and release pages are NOT repo targets — they fall
        // through to the plain page path.
        assert!(parse_github_url("https://github.com/R3vll/R3v-code/issues/6").is_none());
        assert!(parse_github_url("https://github.com/R3vll/R3v-code/pull/6").is_none());
        assert!(parse_github_url("https://github.com/R3vll/R3v-code/releases").is_none());
        assert!(parse_github_url("https://gitlab.com/foo/bar").is_none());
        assert!(parse_github_url("https://github.com/only-owner").is_none());
        assert!(parse_github_url("https://github.com/R3vll/R3v-code/tree").is_none());
    }

    #[test]
    fn branch_candidates_go_longest_first() {
        let segments = vec!["feature".to_string(), "foo".to_string(), "src".to_string()];
        assert_eq!(
            split_branch_candidates(&segments),
            vec![
                ("feature/foo/src".to_string(), String::new()),
                ("feature/foo".to_string(), "src".to_string()),
                ("feature".to_string(), "foo/src".to_string()),
            ]
        );
        assert_eq!(
            split_branch_candidates(&["main".to_string()]),
            vec![("main".to_string(), String::new())]
        );
    }

    #[test]
    fn tree_filtering_skips_generated_dirs_and_caps() {
        let entries: Vec<TreeEntry> = (0..600)
            .map(|i| TreeEntry {
                path: format!("src/file{i}.rs"),
                entry_type: "blob".into(),
                size: 100,
            })
            .chain([
                TreeEntry {
                    path: "node_modules/react/index.js".into(),
                    entry_type: "blob".into(),
                    size: 100,
                },
                TreeEntry {
                    path: "target/debug/r3v_code".into(),
                    entry_type: "blob".into(),
                    size: 100,
                },
                TreeEntry {
                    path: "README.md".into(),
                    entry_type: "blob".into(),
                    size: 100,
                },
            ])
            .collect();
        let (kept, dropped, total) = filter_tree(entries);
        assert_eq!(total, 603);
        assert_eq!(dropped, 2);
        assert_eq!(kept.len(), MAX_TREE_ENTRIES);
        assert!(kept.iter().all(|e| !is_skipped_path(&e.path)));
    }

    #[test]
    fn readme_found_prefers_markdown() {
        let entries = vec![
            TreeEntry {
                path: "README.txt".into(),
                entry_type: "blob".into(),
                size: 10,
            },
            TreeEntry {
                path: "README.md".into(),
                entry_type: "blob".into(),
                size: 10,
            },
            TreeEntry {
                path: "docs/README.md".into(),
                entry_type: "blob".into(),
                size: 10,
            },
        ];
        assert_eq!(
            find_readme(&entries, "").map(|e| e.path.as_str()),
            Some("README.md")
        );
        // Inside a subdirectory, only that directory's own README counts.
        assert_eq!(
            find_readme(&entries, "docs/").map(|e| e.path.as_str()),
            Some("docs/README.md")
        );
        assert!(find_readme(&entries, "src/").is_none());
    }

    #[test]
    fn key_files_follow_priority_and_skip_binaries() {
        let entries = vec![
            TreeEntry {
                path: "src/main.rs".into(),
                entry_type: "blob".into(),
                size: 100,
            },
            TreeEntry {
                path: "Cargo.toml".into(),
                entry_type: "blob".into(),
                size: 100,
            },
            TreeEntry {
                path: "logo.png".into(),
                entry_type: "blob".into(),
                size: 100,
            },
            TreeEntry {
                path: "huge.bin".into(),
                entry_type: "blob".into(),
                size: 100,
            },
            TreeEntry {
                path: ".github/workflows/ci.yml".into(),
                entry_type: "blob".into(),
                size: 100,
            },
            TreeEntry {
                path: "README.md".into(),
                entry_type: "blob".into(),
                size: 100,
            },
        ];
        let picked = select_key_files(&entries, "");
        assert_eq!(picked[0].path, "Cargo.toml");
        assert_eq!(picked[1].path, "src/main.rs");
        assert!(picked.iter().any(|e| e.path == ".github/workflows/ci.yml"));
        assert!(picked.iter().all(|e| e.path != "logo.png"));
        assert!(picked.iter().all(|e| e.path != "README.md"));
    }

    #[test]
    fn language_shares_sum_and_order() {
        let value: Value =
            serde_json::from_str(r#"{"Rust": 8000, "Python": 2000, "Shell": 0}"#).unwrap();
        let top = top_languages(&value, 5);
        assert_eq!(top.len(), 2);
        assert_eq!(top[0].0, "Rust");
        assert!((top[0].1 - 0.8).abs() < 0.001);
        assert!((top[1].1 - 0.2).abs() < 0.001);
    }

    #[test]
    fn rate_limit_detection_matches_codebase_rule() {
        let now = 1_700_000_000;
        // 403 with quota left is a real authorization failure, not a limit.
        assert!(rate_limit_message(reqwest::StatusCode::FORBIDDEN, Some(37), None, now).is_none());
        assert!(rate_limit_message(reqwest::StatusCode::NOT_FOUND, Some(0), None, now).is_none());
        // 403 with zero remaining is a limit, with the reset time in it.
        let message = rate_limit_message(
            reqwest::StatusCode::FORBIDDEN,
            Some(0),
            Some(now + 600),
            now,
        )
        .unwrap();
        assert!(message.contains("rate limit"));
        assert!(message.contains("10 minutes"));
        // 429 is a limit even without a remaining header.
        assert!(
            rate_limit_message(reqwest::StatusCode::TOO_MANY_REQUESTS, None, None, now).is_some()
        );
    }

    #[test]
    fn tree_rendering_indents_and_caps() {
        let entries = vec![
            TreeEntry {
                path: "src".into(),
                entry_type: "tree".into(),
                size: 0,
            },
            TreeEntry {
                path: "src/main.rs".into(),
                entry_type: "blob".into(),
                size: 100,
            },
            TreeEntry {
                path: "Cargo.toml".into(),
                entry_type: "blob".into(),
                size: 100,
            },
        ];
        let rendered = render_tree(&entries, "", 3);
        assert!(rendered.contains("src/\n"));
        assert!(rendered.contains("  main.rs\n"));
        assert!(rendered.contains("Cargo.toml\n"));
        assert!(!rendered.contains("more entries"));
    }

    #[test]
    fn language_for_common_paths() {
        assert_eq!(language_for_path("src/main.rs"), Some("Rust"));
        assert_eq!(language_for_path("x.py"), Some("Python"));
        assert_eq!(language_for_path("README.md"), Some("Markdown"));
        assert_eq!(language_for_path("no-extension"), None);
        assert_eq!(language_for_path("archive.tar.gz"), None);
    }

    #[test]
    fn parses_gist_urls() {
        let plain =
            parse_gist_url("https://gist.github.com/octocat/ea89d5b710bd9a082eef215c0e2f90a7")
                .unwrap();
        assert_eq!(plain.id, "ea89d5b710bd9a082eef215c0e2f90a7");
        assert!(plain.revision.is_none());
        assert!(plain.file.is_none());

        // A bare id (no user) and the www host are accepted.
        let bare =
            parse_gist_url("https://www.gist.github.com/ea89d5b710bd9a082eef215c0e2f90a7").unwrap();
        assert_eq!(bare.id, "ea89d5b710bd9a082eef215c0e2f90a7");

        // Revision and a #file- anchor.
        let anchored = parse_gist_url(
            "https://gist.github.com/octocat/ea89d5b710bd9a082eef215c0e2f90a7/d1ed1e1e3674f996096f73143826292a67b55d09#file-hello-py",
        )
        .unwrap();
        assert_eq!(
            anchored.revision.as_deref(),
            Some("d1ed1e1e3674f996096f73143826292a67b55d09")
        );
        assert_eq!(anchored.file.as_deref(), Some("hello-py"));

        // The API form works too.
        let api = parse_gist_url("https://api.github.com/gists/ea89d5b710bd9a082eef215c0e2f90a7")
            .unwrap();
        assert_eq!(api.id, "ea89d5b710bd9a082eef215c0e2f90a7");
        assert!(api.revision.is_none());

        // Not gists: a user page alone, a non-hex id, a repo URL, another host.
        assert!(parse_gist_url("https://gist.github.com/octocat").is_none());
        assert!(parse_gist_url("https://gist.github.com/octocat/not-a-gist").is_none());
        assert!(parse_gist_url("https://github.com/octocat/Hello-World").is_none());
        assert!(parse_gist_url("https://example.com/ea89d5b710bd9a082eef215c0e2f90a7").is_none());
    }

    #[test]
    fn gist_file_anchors_match_slugs() {
        assert_eq!(gist_file_slug("hello.py"), "hello-py");
        assert_eq!(gist_file_slug("My Notes.md"), "my-notes-md");
        assert_eq!(gist_file_slug(".gitignore"), "gitignore");
        assert!(gist_file_matches_anchor("hello.py", "hello-py"));
        assert!(gist_file_matches_anchor("hello.py", "hello.py"));
        assert!(!gist_file_matches_anchor("hello.py", "other-py"));
    }

    #[test]
    fn player_response_caption_tracks_include_auto() {
        // The list endpoint omits auto tracks; the player response does
        // not. One track is signed (no baseUrl) and must be skipped.
        let player: Value = serde_json::from_str(
            r#"{"captions":{"playerCaptionsTracklistRenderer":{"captionTracks":[
                {"baseUrl":"https://www.youtube.com/api/timedtext?v=x&lang=en&kind=asr&fmt=srv3","languageCode":"en","name":{"simpleText":"English (auto-generated)"},"kind":"asr"},
                {"baseUrl":"https://www.youtube.com/api/timedtext?v=x&lang=fr&fmt=srv3","languageCode":"fr","name":{"simpleText":"French"}},
                {"signatureCipher":"s=abc&sp=sig&url=https://example.invalid/t","languageCode":"de","name":{"simpleText":"German"}}
            ]}}}"#,
        )
        .unwrap();
        let (tracks, skipped) = parse_player_caption_tracks(&player);
        assert_eq!(tracks.len(), 2);
        assert_eq!(skipped, 1);
        assert_eq!(tracks[0].lang_code, "en");
        assert!(tracks[0].auto_generated);
        assert_eq!(tracks[1].lang_code, "fr");
        assert!(!tracks[1].auto_generated);
        assert_eq!(
            with_json3_format(&tracks[0].base_url),
            "https://www.youtube.com/api/timedtext?v=x&lang=en&kind=asr&fmt=json3"
        );
        assert_eq!(
            with_json3_format("https://example.invalid/timedtext?v=x&lang=es"),
            "https://example.invalid/timedtext?v=x&lang=es&fmt=json3"
        );
    }

    #[test]
    fn player_response_extraction_matches_braces_in_strings() {
        let html = r#"var ytInitialPlayerResponse = {"videoDetails":{"title":"A } tricky { title"},"captions":{"playerCaptionsTracklistRenderer":{"captionTracks":[]}}};"#;
        let player = extract_player_response(html).unwrap();
        assert_eq!(
            player
                .get("videoDetails")
                .and_then(|details| details.get("title"))
                .and_then(Value::as_str),
            Some("A } tricky { title")
        );
        assert!(extract_player_response("<html>no player here</html>").is_none());
    }

    #[test]
    fn webvtt_parsing_drops_timestamps_and_rejects_non_vtt() {
        let vtt = "WEBVTT\nKind: captions\nLanguage: en\n\n00:00:00.000 --> 00:00:02.166\nHello world\n\n00:00:02.166 --> 00:00:04.000\nSecond line.\n";
        assert_eq!(parse_webvtt(vtt), "Hello world Second line.");
        // A JSON error body is not a transcript.
        assert_eq!(parse_webvtt("{\"error\":\"not found\"}"), "");
        assert_eq!(parse_webvtt(""), "");
    }

    #[test]
    fn chapters_parse_with_timestamps() {
        let player: Value = serde_json::from_str(
            r#"{"playerOverlays":{"playerOverlayRenderer":{"decoratedPlayerBarRenderer":{"decoratedPlayerBarRenderer":{"playerBarMultiMarkersMapRenderer":{"markersMap":[
                {"key":"OTHER","value":{}},
                {"key":"DESCRIPTION","value":{"chapters":[
                    {"chapterRenderer":{"title":{"simpleText":"Intro"},"timeRangeStartMillis":0}},
                    {"chapterRenderer":{"title":{"simpleText":"The demo"},"timeRangeStartMillis":183000}},
                    {"chapterRenderer":{"title":{"simpleText":"Outro"},"timeRangeStartMillis":3661000}}
                ]}}
            ]}}}}}}"#,
        )
        .unwrap();
        let chapters = parse_chapters(&player);
        assert_eq!(chapters.len(), 3);
        assert_eq!(chapters[0], ("0:00".to_string(), "Intro".to_string()));
        assert_eq!(chapters[1], ("3:03".to_string(), "The demo".to_string()));
        assert_eq!(chapters[2], ("1:01:01".to_string(), "Outro".to_string()));
        assert!(parse_chapters(&Value::Null).is_empty());
    }

    #[test]
    fn whisper_multipart_body_shape() {
        let body = build_whisper_multipart("----test-boundary", "audio.mp3", b"FAKEAUDIO");
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("name=\"model\""));
        assert!(text.contains("whisper-1"));
        assert!(text.contains("filename=\"audio.mp3\""));
        assert!(text.contains("Content-Type: audio/mpeg"));
        assert!(text.contains("FAKEAUDIO"));
        assert!(text.ends_with("--test-boundary--\r\n"));
        assert_eq!(audio_content_type("clip.m4a"), "audio/mp4");
        assert_eq!(
            audio_content_type("clip.unknown"),
            "application/octet-stream"
        );
    }

    #[test]
    fn parses_gist_files_sorted_with_content() {
        let value: Value = serde_json::from_str(
            r#"{"description":"demo","owner":{"login":"octocat"},"files":{
                "b.py":{"filename":"b.py","language":"Python","size":10,"raw_url":"https://example.invalid/b.py","truncated":false,"content":"print(1)\n"},
                "a.txt":{"filename":"a.txt","language":"Text","size":3,"raw_url":"https://example.invalid/a.txt","truncated":false,"content":"hi\n"}
            }}"#,
        )
        .unwrap();
        let files = parse_gist_files(&value);
        assert_eq!(files.len(), 2);
        // Sorted by file name, not API order.
        assert_eq!(files[0].filename, "a.txt");
        assert_eq!(files[1].filename, "b.py");
        assert_eq!(files[1].language.as_deref(), Some("Python"));
        assert_eq!(files[1].content.as_deref(), Some("print(1)\n"));
        assert!(!files[1].truncated);
        assert_eq!(parse_gist_files(&Value::Null).len(), 0);
    }

    #[test]
    fn wayin_video_url_detection() {
        // Reels and short-form links Wayin can transcribe.
        assert!(is_wayin_video_url(
            "https://www.instagram.com/reel/C123abcXYZ/"
        ));
        assert!(is_wayin_video_url(
            "https://www.facebook.com/reel/123456789/"
        ));
        assert!(is_wayin_video_url(
            "https://www.tiktok.com/@someone/video/7345678901234567890"
        ));
        assert!(is_wayin_video_url("https://vm.tiktok.com/ZMabc123/"));
        assert!(is_wayin_video_url("https://vimeo.com/123456789"));
        assert!(is_wayin_video_url(
            "https://www.dailymotion.com/video/x8abc12"
        ));
        assert!(is_wayin_video_url("https://www.twitch.tv/videos/123456789"));
        assert!(is_wayin_video_url("https://fb.watch/abc123/"));
        // Not video links: a plain profile page still goes to the page
        // path, and YouTube goes through summarize_youtube instead.
        assert!(!is_wayin_video_url("https://www.instagram.com/octocat/"));
        assert!(!is_wayin_video_url("https://www.facebook.com/octocat"));
        assert!(!is_wayin_video_url(
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ"
        ));
        assert!(!is_wayin_video_url("https://example.com/article"));
        assert!(!is_wayin_video_url("not a url"));
    }

    #[test]
    fn wayin_transcript_parsing_keeps_speakers() {
        // Fixture shape copied from the WayinVideo transcription docs
        // (GET /transcripts/results/{id}).
        let json = r#"{"data":{"status":"SUCCEEDED","cost_usage":27.0,"transcript":[
            {"text":"Welcome to today's presentation","language":null,"start":200,"end":4500,"speaker":"Speaker 1"},
            {"text":"Thanks for coming","language":null,"start":5000,"end":8200,"speaker":"Speaker 2"},
            {"text":"Let's begin","language":null,"start":9000,"end":11000,"speaker":"Speaker 2"}
        ]}}"#;
        let (text, cost) = parse_wayin_transcript(json).unwrap();
        assert_eq!(cost, Some(27.0));
        assert!(text.contains("[Speaker 1] Welcome to today's presentation"));
        assert!(text.contains("[Speaker 2] Thanks for coming Let's begin"));
        // A body with no segments is not a transcript.
        assert!(
            parse_wayin_transcript(r#"{"data":{"status":"SUCCEEDED","transcript":[]}}"#).is_none()
        );
        assert!(parse_wayin_transcript("not json").is_none());
    }

    #[test]
    fn wayin_summary_parsing_renders_highlights() {
        // Fixture shape copied from the WayinVideo summarization docs
        // (GET /summaries/results/{id}).
        let json = r##"{"data":{"status":"SUCCEEDED","title":"sample title","summary":"sample summary text","tags":["#topic1"],"highlights":[
            {"start":0,"end":196000,"desc":"sample section title","events":[{"timestamp":160,"desc":"sample event description"}]}
        ],"cost_usage":54.0}}"##;
        let (text, cost) = parse_wayin_summary(json).unwrap();
        assert_eq!(cost, Some(54.0));
        assert!(text.contains("sample summary text"));
        assert!(text.contains("0:00 sample section title"));
        assert!(parse_wayin_summary(r#"{"data":{"status":"SUCCEEDED"}}"#).is_none());
    }

    #[test]
    fn wayin_task_and_status_parsing() {
        assert_eq!(
            parse_wayin_task_id(
                r#"{"data":{"id":"trans_proj_001","name":"sample","status":"CREATED"}}"#
            ),
            Some("trans_proj_001".to_string())
        );
        assert!(parse_wayin_task_id(r#"{"data":{"status":"CREATED"}}"#).is_none());
        let (status, error, cost) = parse_wayin_status(
            r#"{"data":{"status":"FAILED","error_message":"video is private","cost_usage":0.0}}"#,
        );
        assert_eq!(status, "FAILED");
        assert_eq!(error.as_deref(), Some("video is private"));
        assert_eq!(cost, Some(0.0));
        let (status, error, _) = parse_wayin_status(r#"{"data":{"status":"ONGOING"}}"#);
        assert_eq!(status, "ONGOING");
        assert!(error.is_none());
    }

    #[test]
    fn wayin_error_classification() {
        assert!(
            classify_wayin_error(reqwest::StatusCode::FORBIDDEN, "")
                .contains("rejected the API key")
        );
        assert!(
            classify_wayin_error(
                reqwest::StatusCode::BAD_REQUEST,
                r#"{"message":"Your API units are insufficient. Please purchase more to continue"}"#
            )
            .contains("API Units are insufficient")
        );
        assert!(
            classify_wayin_error(
                reqwest::StatusCode::BAD_REQUEST,
                r#"{"message":"unsupported video format"}"#
            )
            .contains("rejected the video")
        );
        assert!(
            classify_wayin_error(reqwest::StatusCode::TOO_MANY_REQUESTS, "").contains("rate limit")
        );
    }
}
