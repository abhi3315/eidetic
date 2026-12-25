//! The local screen's client (docs/screen.md, ADR-0017): the picture of an
//! asset (a photo's medium thumbnail, a video's numbered grid of frames)
//! sent to an Ollama server on this machine, and its verdict read back.
//!
//! The egress rule lives here: the endpoint is a literal loopback address
//! (no name is resolved, so nothing can point it elsewhere), no redirect is
//! followed, no proxy is used, and cloud models are refused.

use crate::{Error, Result, glyphs, video};
use base64::Engine;
use eidetic_core::screen::{Flag, Screen, Verdict};
use image::{DynamicImage, Rgb, RgbImage};
use serde_json::{Value, json};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::time::Duration;

/// Ollama's port when the endpoint names none.
pub const DEFAULT_PORT: u16 = 11434;
/// Frames in a video's grid.
pub const GRID_FRAMES: usize = 8;
const GRID_COLS: u32 = 4;
const GRID_ROWS: u32 = 2;
/// One grid cell's side, px.
pub const CELL: u32 = 480;
/// The frame numbers' scale over the 5x7 font.
const NUMBER_SCALE: u32 = 4;
const GRID_JPEG_QUALITY: u8 = 85;
/// Listing the server's models: it answers at once, or it is not well.
const TAGS_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest reason kept, in characters.
const REASON_CHARS: usize = 200;

/// Where the screen sends pictures: an address on this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Endpoint(SocketAddr);

impl std::fmt::Display for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "http://{}", self.0)
    }
}

impl Endpoint {
    /// `[http://]HOST[:PORT][/]`, HOST a literal IP or `localhost` (read as
    /// 127.0.0.1, never resolved), refused unless it is a loopback address.
    /// Nothing is resolved or opened here.
    pub fn parse(input: &str) -> Result<Endpoint> {
        let invalid = |why| Error::ScreenEndpointInvalid {
            input: input.to_string(),
            why,
        };
        let rest = match input.get(..7) {
            Some(scheme) if scheme.eq_ignore_ascii_case("http://") => &input[7..],
            _ if input.contains("://") => return Err(invalid("only plain http:// is spoken")),
            _ => input,
        };
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        if rest.is_empty() {
            return Err(invalid("no host"));
        }
        if rest.contains(['/', '?', '#']) {
            return Err(invalid("a path or query is not allowed"));
        }
        if rest.contains('@') {
            return Err(invalid("a user name is not allowed"));
        }
        let (host, port) = if let Ok(ip) = rest.parse::<IpAddr>() {
            // A bare IPv6 address, or an IPv4 one without a port.
            (Some(ip), None)
        } else if let Some(inner) = rest.strip_prefix('[') {
            let (host, after) = inner
                .split_once(']')
                .ok_or_else(|| invalid("an unclosed ["))?;
            let port = match after {
                "" => None,
                p => Some(p.strip_prefix(':').ok_or_else(|| invalid("text after ]"))?),
            };
            (
                Some(host.parse().map_err(|_| invalid("not an IPv6 address"))?),
                port,
            )
        } else {
            let (host, port) = match rest.rsplit_once(':') {
                Some((h, p)) => (h, Some(p)),
                None => (rest, None),
            };
            let ip = if host.eq_ignore_ascii_case("localhost") {
                Some(IpAddr::V4(Ipv4Addr::LOCALHOST))
            } else {
                host.parse().ok()
            };
            (ip, port)
        };
        let ip = host.ok_or_else(|| invalid("the host must be localhost or an IP address"))?;
        let port = match port {
            None => DEFAULT_PORT,
            Some(p) => p
                .parse::<u16>()
                .ok()
                .filter(|p| *p != 0)
                .ok_or_else(|| invalid("the port must be 1-65535"))?,
        };
        let endpoint = Endpoint(SocketAddr::new(ip, port));
        if !ip.is_loopback() {
            return Err(Error::ScreenEndpointRemote {
                endpoint: endpoint.to_string(),
            });
        }
        Ok(endpoint)
    }

    fn url(&self, path: &str) -> String {
        format!("{self}{path}")
    }
}

/// What one request was for, in error messages.
const TAGS: &str = "the model list (/api/tags)";
const CHAT: &str = "a screen request (/api/chat)";

/// A connection to the local Ollama server, with the model to screen with.
pub struct Ollama {
    agent: ureq::Agent,
    endpoint: Endpoint,
    model: String,
    digest: String,
}

/// The request outcome before the body is read: a 200 body, or why not.
enum Reply {
    Ok(String),
    Status(u16, String),
}

impl Ollama {
    /// Ask the server at `endpoint` for `model`: refused when nothing
    /// answers, the model is not there, or it is a cloud model.
    pub fn connect(endpoint: Endpoint, model: &str) -> Result<Ollama> {
        if is_cloud_tag(model) {
            return Err(Error::ScreenCloudModel {
                model: model.to_string(),
            });
        }
        let agent = ureq::AgentBuilder::new()
            .redirects(0)
            .try_proxy_from_env(false)
            .build();
        let mut client = Ollama {
            agent,
            endpoint,
            model: model.to_string(),
            digest: String::new(),
        };
        let req = client.agent.get(&endpoint.url("/api/tags"));
        let body = match client.send(req, None, TAGS, TAGS_TIMEOUT)? {
            Reply::Ok(body) => body,
            Reply::Status(status, detail) => {
                return Err(Error::ScreenStatus {
                    subject: TAGS,
                    status,
                    detail,
                });
            }
        };
        let tags: Value = serde_json::from_str(&body).map_err(|e| Error::ScreenStatus {
            subject: TAGS,
            status: 200,
            detail: format!("not JSON: {e}"),
        })?;
        client.digest = find_model(&tags, model).map_err(|e| match e {
            Found::Missing => client.missing(String::new()),
            Found::Cloud => Error::ScreenCloudModel {
                model: model.to_string(),
            },
            // Verdicts are kept per digest, so one cannot be keyed on nothing.
            Found::NoDigest => Error::ScreenStatus {
                subject: TAGS,
                status: 200,
                detail: format!("no digest listed for {model}"),
            },
        })?;
        Ok(client)
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// The model's digest as the server lists it: what a verdict is kept
    /// against.
    pub fn digest(&self) -> &str {
        &self.digest
    }

    pub fn endpoint(&self) -> Endpoint {
        self.endpoint
    }

    fn missing(&self, detail: String) -> Error {
        Error::OllamaModelMissing {
            endpoint: self.endpoint.to_string(),
            model: self.model.clone(),
            detail,
        }
    }

    /// Screen one picture, waiting at most `timeout` for the answer.
    pub fn screen(&self, picture: &Picture, timeout: Duration) -> Result<Verdict> {
        let body = chat_body(&self.model, picture);
        let req = self.agent.post(&self.endpoint.url("/api/chat"));
        match self.send(req, Some(body.to_string()), CHAT, timeout)? {
            Reply::Ok(text) => {
                let reply: Value = serde_json::from_str(&text)
                    .map_err(|e| Error::ScreenReply(format!("not JSON: {e}")))?;
                parse_reply(&reply)
            }
            Reply::Status(status, detail) => {
                if status == 404 || mentions_missing_model(&detail) {
                    Err(self.missing(if detail.is_empty() {
                        String::new()
                    } else {
                        format!(" (it said: {detail})")
                    }))
                } else {
                    Err(Error::ScreenStatus {
                        subject: CHAT,
                        status,
                        detail,
                    })
                }
            }
        }
    }

    /// Send one request with its own deadline. A redirect is an error, as
    /// is any failure to connect or to read; a status other than 200 comes
    /// back with the server's `error` text.
    fn send(
        &self,
        req: ureq::Request,
        body: Option<String>,
        subject: &'static str,
        timeout: Duration,
    ) -> Result<Reply> {
        let req = req.timeout(timeout);
        let sent = match body {
            Some(body) => req
                .set("Content-Type", "application/json")
                .send_string(&body),
            None => req.call(),
        };
        let response = match sent {
            Ok(r) => r,
            Err(ureq::Error::Status(_, r)) => r,
            Err(ureq::Error::Transport(t)) => return Err(self.transport(t, subject, timeout)),
        };
        let status = response.status();
        if (300..400).contains(&status) {
            let location = response
                .header("Location")
                .map(|l| format!(" to {l}"))
                .unwrap_or_default();
            return Err(Error::ScreenRedirect {
                endpoint: self.endpoint.to_string(),
                subject,
                status,
                location,
            });
        }
        let text = response
            .into_string()
            .map_err(|e| self.io(e, subject, timeout))?;
        if status == 200 {
            return Ok(Reply::Ok(text));
        }
        let json = serde_json::from_str::<Value>(&text).ok();
        let error = json.as_ref().and_then(|v| v["error"].as_str());
        Ok(Reply::Status(status, printable(error.unwrap_or(&text))))
    }

    fn transport(&self, t: ureq::Transport, subject: &'static str, timeout: Duration) -> Error {
        if t.kind() == ureq::ErrorKind::TooManyRedirects {
            return Error::ScreenRedirect {
                endpoint: self.endpoint.to_string(),
                subject,
                status: 0,
                location: String::new(),
            };
        }
        let timed_out = std::error::Error::source(&t)
            .and_then(|s| s.downcast_ref::<std::io::Error>())
            .is_some_and(is_timeout)
            || t.to_string().contains("timed out");
        if timed_out {
            return Error::ScreenTimeout {
                subject,
                secs: timeout.as_secs(),
            };
        }
        Error::OllamaUnreachable {
            endpoint: self.endpoint.to_string(),
            model: self.model.clone(),
            detail: t.to_string(),
        }
    }

    fn io(&self, e: std::io::Error, subject: &'static str, timeout: Duration) -> Error {
        if is_timeout(&e) {
            Error::ScreenTimeout {
                subject,
                secs: timeout.as_secs(),
            }
        } else {
            Error::OllamaUnreachable {
                endpoint: self.endpoint.to_string(),
                model: self.model.clone(),
                detail: e.to_string(),
            }
        }
    }
}

fn is_timeout(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    )
}

fn mentions_missing_model(detail: &str) -> bool {
    let d = detail.to_ascii_lowercase();
    d.contains("model") && d.contains("not found")
}

/// A tag naming an Ollama cloud model (`gpt-oss:120b-cloud`, `…:cloud`).
fn is_cloud_tag(name: &str) -> bool {
    name.rsplit_once(':')
        .is_some_and(|(_, tag)| tag.to_ascii_lowercase().ends_with("cloud"))
}

enum Found {
    Missing,
    Cloud,
    NoDigest,
}

/// The digest of `model` in an `/api/tags` answer (`model:latest` when the
/// name has no tag). A cloud entry is refused: one with a remote host or
/// remote model, or a cloud tag. So is an entry with no digest.
fn find_model(tags: &Value, model: &str) -> std::result::Result<String, Found> {
    let latest = format!("{model}:latest");
    let entry = tags["models"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|m| {
            let name = m["name"].as_str().or_else(|| m["model"].as_str());
            name.is_some_and(|n| n == model || n == latest)
        })
        .ok_or(Found::Missing)?;
    let set = |k: &str| entry[k].as_str().is_some_and(|s| !s.is_empty());
    let name = entry["name"].as_str().unwrap_or(model);
    if set("remote_host") || set("remote_model") || is_cloud_tag(name) {
        return Err(Found::Cloud);
    }
    entry["digest"]
        .as_str()
        .filter(|d| !d.is_empty())
        .map(str::to_string)
        .ok_or(Found::NoDigest)
}

/// What one request shows the model.
pub enum Picture {
    /// A photo's medium thumbnail, as stored.
    Photo(Vec<u8>),
    /// A video's numbered grid of `frames` frames, JPEG.
    Video { jpeg: Vec<u8>, frames: usize },
}

const FLAG_MEANINGS: &str = "\
- screenshot: a screenshot of a phone or computer screen\n\
- document: a photographed document, page, form or whiteboard\n\
- receipt: a receipt, bill, ticket or invoice\n\
- app-screen: a chat, app or website screen, photographed or captured\n\
- qr-code: a QR code or barcode is the subject\n\
- bathroom: a bathroom or toilet scene\n\
- medical: a medical scene, injury, prescription or test result\n\
- nudity: nudity or partial nudity\n\
- id: an identity document (passport, licence, ID card)";

fn instructions(what: &str) -> String {
    format!(
        "You screen a personal photo library for a highlight-reel editor. {what}\n\
         Reply with JSON only: {{\"score\": 1-10, \"flags\": [...], \"reason\": \"...\"}}.\n\
         score: how good a shot this is for a reel of the owner's life (1 = worthless, 10 = \
         a highlight).\n\
         flags: every one that applies, from this list only (an empty list when none does):\n\
         {FLAG_MEANINGS}\n\
         reason: one short line saying what the picture shows. Never copy names, numbers, \
         addresses or any text read from documents, IDs or screens."
    )
}

/// The request's text for `picture`.
fn prompt(picture: &Picture) -> String {
    match picture {
        Picture::Photo(_) => instructions("Here is one photo."),
        Picture::Video { frames, .. } => instructions(&format!(
            "Here are {frames} frames of one video, numbered 1-{frames} left to right, top to \
             bottom; judge the video as a whole."
        )),
    }
}

/// The JSON schema the server constrains the answer to.
fn reply_schema() -> Value {
    let flags: Vec<&str> = Flag::MODEL.iter().map(|f| f.slug()).collect();
    json!({
        "type": "object",
        "properties": {
            "score": {"type": "integer", "minimum": 1, "maximum": 10},
            "flags": {"type": "array", "items": {"type": "string", "enum": flags}},
            "reason": {"type": "string"},
        },
        "required": ["score", "flags", "reason"],
    })
}

/// The `/api/chat` request for `picture`.
fn chat_body(model: &str, picture: &Picture) -> Value {
    let bytes = match picture {
        Picture::Photo(b) | Picture::Video { jpeg: b, .. } => b,
    };
    json!({
        "model": model,
        "stream": false,
        "think": false,
        "format": reply_schema(),
        "options": {"temperature": 0},
        "messages": [{
            "role": "user",
            "content": prompt(picture),
            "images": [base64::engine::general_purpose::STANDARD.encode(bytes)],
        }],
    })
}

/// The verdict in an `/api/chat` answer: the JSON in `message.content`, or,
/// when that is empty or not JSON, in `message.thinking` (some models put it
/// there even with thinking off). A flag this build does not know becomes
/// [`Flag::Unrecognised`]; the reason is cut to one line.
pub fn parse_reply(reply: &Value) -> Result<Verdict> {
    let message = &reply["message"];
    let mut why = String::from("no JSON object in message.content or message.thinking");
    for field in ["content", "thinking"] {
        let Some(text) = message[field].as_str().filter(|t| !t.trim().is_empty()) else {
            continue;
        };
        let Some(obj) = json_object(text) else {
            continue;
        };
        match verdict_of(&obj) {
            Ok(v) => return Ok(v),
            Err(e) => why = format!("message.{field}: {e}"),
        }
    }
    Err(Error::ScreenReply(why))
}

/// The first JSON object in `text`, which may sit in a code fence.
fn json_object(text: &str) -> Option<Value> {
    let (start, end) = (text.find('{')?, text.rfind('}')?);
    serde_json::from_str::<Value>(text.get(start..=end)?)
        .ok()
        .filter(Value::is_object)
}

fn verdict_of(obj: &Value) -> std::result::Result<Verdict, String> {
    let score = obj["score"]
        .as_f64()
        .filter(|s| s.fract() == 0.0 && (1.0..=10.0).contains(s))
        .ok_or_else(|| format!("score {} is not a whole number from 1 to 10", obj["score"]))?;
    let raw = obj["flags"]
        .as_array()
        .ok_or_else(|| "flags is not a list".to_string())?;
    let mut flags = Vec::new();
    for f in raw {
        let flag: Flag =
            serde_json::from_value(f.clone()).map_err(|_| format!("flag {f} is not a string"))?;
        if !flags.contains(&flag) {
            flags.push(flag);
        }
    }
    let reason = obj["reason"].as_str().unwrap_or_default();
    let line = reason.lines().map(str::trim).find(|l| !l.is_empty());
    Ok(Verdict {
        screen: Screen {
            score: score as u8,
            flags,
        },
        reason: printable(line.unwrap_or_default()),
    })
}

/// `text` without control characters (a model or server could send terminal
/// escapes), cut to [`REASON_CHARS`]: what is printed and stored.
fn printable(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(REASON_CHARS)
        .collect()
}

/// A photo's picture: its medium thumbnail's bytes.
pub fn photo_picture(thumbnail: &Path) -> Result<Picture> {
    std::fs::read(thumbnail)
        .map(Picture::Photo)
        .map_err(|source| Error::Io {
            path: thumbnail.to_path_buf(),
            source,
        })
}

/// A video's picture: [`GRID_FRAMES`] frames spread from 10% to 90% of it,
/// numbered in a grid. `None` when nothing could be decoded: no duration,
/// or not one frame. Sampling stops at the first frame past its deadline.
/// Needs ffmpeg and ffprobe.
pub fn video_picture(path: &Path, stored_duration: Option<f64>) -> Result<Option<Picture>> {
    let probe = match video::probe(path) {
        Ok(p) => p,
        Err(Error::SubprocessTimeout { .. }) => return Ok(None),
        Err(_) => None,
    };
    let Some(duration) = probe
        .as_ref()
        .and_then(|p| p.duration_secs)
        .or(stored_duration)
        .filter(|d| d.is_finite() && *d > 0.0)
    else {
        return Ok(None);
    };
    // Scaled in ffmpeg, so each frame comes over the pipe at cell size.
    let fit = format!("scale=w={CELL}:h={CELL}:force_original_aspect_ratio=decrease");
    let filter = match probe.as_ref().and_then(video::hdr_to_sdr) {
        Some(sdr) => format!("{sdr},{fit}"),
        None => fit,
    };
    let mut frames = Vec::new();
    for ts in video::even_spread(duration, GRID_FRAMES) {
        match video::extract_frame(path, ts, Some(&filter)) {
            Ok(Some(img)) => frames.push(img),
            Ok(None) => return Ok(None),
            Err(Error::SubprocessTimeout { .. }) => break,
            Err(e) => tracing::debug!("screen grid frame of {}: {e}", path.display()),
        }
    }
    if frames.is_empty() {
        return Ok(None);
    }
    let grid = contact_grid(&frames);
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, GRID_JPEG_QUALITY)
        .encode_image(&grid)
        .map_err(|source| Error::JpegEncode {
            path: path.to_path_buf(),
            source,
        })?;
    Ok(Some(Picture::Video {
        jpeg,
        frames: frames.len(),
    }))
}

/// Up to [`GRID_FRAMES`] frames in a 4x2 grid of [`CELL`]-px cells, left to
/// right then top to bottom, each fitted and centred in its cell on black,
/// with its 1-based number on a black box in the corner.
pub fn contact_grid(frames: &[DynamicImage]) -> RgbImage {
    let mut grid = RgbImage::new(GRID_COLS * CELL, GRID_ROWS * CELL);
    for (i, frame) in frames.iter().take(GRID_FRAMES).enumerate() {
        let (cx, cy) = ((i as u32 % GRID_COLS) * CELL, (i as u32 / GRID_COLS) * CELL);
        let fitted = frame.resize(CELL, CELL, image::imageops::FilterType::Triangle);
        let fitted = fitted.to_rgb8();
        let (ox, oy) = (
            cx + (CELL - fitted.width()) / 2,
            cy + (CELL - fitted.height()) / 2,
        );
        image::imageops::overlay(&mut grid, &fitted, i64::from(ox), i64::from(oy));
        let label = (i + 1).to_string();
        let pad = NUMBER_SCALE * 2;
        let (bw, bh) = (
            label.len() as u32 * glyphs::ADVANCE * NUMBER_SCALE + pad,
            glyphs::HEIGHT * NUMBER_SCALE + 2 * pad,
        );
        for y in cy..cy + bh {
            for x in cx..cx + bw {
                grid.put_pixel(x, y, Rgb([0, 0, 0]));
            }
        }
        glyphs::draw_text(&mut grid, cx + pad, cy + pad, NUMBER_SCALE, &label);
    }
    grid
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_literal_loopback_address_is_an_endpoint() {
        for (input, want) in [
            ("127.0.0.1:11434", "http://127.0.0.1:11434"),
            ("HTTP://LOCALHOST:11434/", "http://127.0.0.1:11434"),
            ("http://localhost", "http://127.0.0.1:11434"),
            ("localhost", "http://127.0.0.1:11434"),
            ("[::1]", "http://[::1]:11434"),
            ("[::1]:8000", "http://[::1]:8000"),
            ("::1", "http://[::1]:11434"),
            ("127.0.0.2:9", "http://127.0.0.2:9"),
        ] {
            let got = Endpoint::parse(input).unwrap_or_else(|e| panic!("{input}: {e}"));
            assert_eq!(got.to_string(), want, "{input}");
        }
        for input in [
            "192.0.2.1",
            "http://192.0.2.1:11434",
            "0.0.0.0",
            "[::ffff:127.0.0.1]",
        ] {
            assert!(
                matches!(
                    Endpoint::parse(input),
                    Err(Error::ScreenEndpointRemote { .. })
                ),
                "{input}"
            );
        }
        for input in [
            "example.com",
            "127.0.0.1.example.com",
            "https://127.0.0.1",
            "http://u@127.0.0.1",
            "127.0.0.1/path",
            "127.0.0.1:11434/api",
            "127.0.0.1?x=1",
            "127.1",
            "127.0.0.1:0",
            "127.0.0.1:99999",
            "[::1",
            "",
            "http://",
        ] {
            assert!(
                matches!(
                    Endpoint::parse(input),
                    Err(Error::ScreenEndpointInvalid { .. })
                ),
                "{input}: {:?}",
                Endpoint::parse(input)
            );
        }
    }

    fn reply(content: &str, thinking: &str) -> Value {
        json!({"message": {"role": "assistant", "content": content, "thinking": thinking}})
    }

    #[test]
    fn a_verdict_is_read_from_content_or_thinking() {
        let v = parse_reply(&reply(
            r#"{"score": 3, "flags": ["receipt"], "reason": "a receipt on a table"}"#,
            "",
        ))
        .unwrap();
        assert_eq!(v.screen.score, 3);
        assert_eq!(v.screen.flags, [Flag::Receipt]);
        assert_eq!(v.reason, "a receipt on a table");

        let v = parse_reply(&reply(
            "",
            "```json\n{\"score\": 9, \"flags\": [], \"reason\": \"kids on a beach\\nmore\"}\n```",
        ))
        .unwrap();
        assert_eq!(v.screen.score, 9);
        assert!(v.screen.flags.is_empty());
        assert_eq!(v.reason, "kids on a beach", "one line");

        // Content that is not JSON falls back to thinking too.
        let v = parse_reply(&reply(
            "I think...",
            r#"{"score": 5, "flags": [], "reason": "x"}"#,
        ))
        .unwrap();
        assert_eq!(v.screen.score, 5);

        // Terminal escapes in the reason are dropped.
        let v = parse_reply(&reply(
            &json!({"score": 6, "flags": [], "reason": "a \u{1b}]0;title\u{7}dog\r on grass"})
                .to_string(),
            "",
        ))
        .unwrap();
        assert_eq!(v.reason, "a ]0;titledog on grass");
    }

    #[test]
    fn a_reply_without_a_verdict_is_an_error() {
        for r in [
            reply("", ""),
            reply("no json here", "nor here"),
            reply(r#"{"score": 11, "flags": [], "reason": ""}"#, ""),
            reply(r#"{"score": 2.5, "flags": [], "reason": ""}"#, ""),
            reply(r#"{"score": 4, "flags": "none", "reason": ""}"#, ""),
            json!({"done": true}),
        ] {
            assert!(matches!(parse_reply(&r), Err(Error::ScreenReply(_))), "{r}");
        }
    }

    #[test]
    fn unknown_flags_fail_closed_and_long_reasons_are_cut() {
        let long = "x".repeat(500);
        let v = parse_reply(&reply(
            &json!({"score": 8, "flags": ["tattoo", "screenshot", "screenshot"], "reason": long})
                .to_string(),
            "",
        ))
        .unwrap();
        assert_eq!(v.screen.flags, [Flag::Unrecognised, Flag::Screenshot]);
        assert!(v.screen.is_private());
        assert_eq!(v.reason.chars().count(), REASON_CHARS);
    }

    #[test]
    fn cloud_models_are_refused_by_tag_or_by_remote_fields() {
        assert!(is_cloud_tag("gpt-oss:120b-cloud"));
        assert!(is_cloud_tag("qwen3:cloud"));
        assert!(!is_cloud_tag("gemma4:12b"));
        assert!(!is_cloud_tag("cloudy"));
        let tags = json!({"models": [
            {"name": "gemma4:12b", "digest": "abc"},
            {"name": "llava:latest", "digest": "def"},
            {"name": "remote:7b", "digest": "x", "remote_host": "https://ollama.com:443"},
            {"name": "other:7b", "digest": "y", "remote_model": "other"},
            {"name": "gpt-oss:120b-cloud", "digest": "z"},
        ]});
        assert_eq!(find_model(&tags, "gemma4:12b").ok().as_deref(), Some("abc"));
        assert_eq!(find_model(&tags, "llava").ok().as_deref(), Some("def"));
        assert!(matches!(find_model(&tags, "gemma4"), Err(Found::Missing)));
        for m in ["remote:7b", "other:7b", "gpt-oss:120b-cloud"] {
            assert!(matches!(find_model(&tags, m), Err(Found::Cloud)), "{m}");
        }
    }

    #[test]
    fn a_model_listed_without_a_digest_is_refused() {
        let tags = json!({"models": [
            {"name": "bare:7b"},
            {"name": "blank:7b", "digest": ""},
        ]});
        for m in ["bare:7b", "blank:7b"] {
            assert!(matches!(find_model(&tags, m), Err(Found::NoDigest)), "{m}");
        }
    }

    #[test]
    fn the_request_carries_the_schema_the_prompt_and_the_picture() {
        let body = chat_body(
            "gemma4:12b",
            &Picture::Video {
                jpeg: vec![1, 2, 3],
                frames: 7,
            },
        );
        assert_eq!(body["stream"], false);
        assert_eq!(body["think"], false);
        assert_eq!(body["options"]["temperature"], 0);
        assert_eq!(body["messages"][0]["images"][0], "AQID");
        let text = body["messages"][0]["content"].as_str().unwrap();
        assert!(
            text.contains("7 frames of one video, numbered 1-7"),
            "{text}"
        );
        assert!(text.contains("Never copy names, numbers"), "{text}");
        let allowed = body["format"]["properties"]["flags"]["items"]["enum"]
            .as_array()
            .unwrap();
        assert_eq!(allowed.len(), Flag::MODEL.len());
        assert!(!allowed.contains(&json!("unrecognised")));
    }

    #[test]
    fn the_grid_places_and_numbers_each_frame() {
        let colours = [[200u8, 0, 0], [0, 200, 0], [0, 0, 200]];
        let frames: Vec<DynamicImage> = (0..GRID_FRAMES)
            .map(|i| {
                DynamicImage::ImageRgb8(RgbImage::from_pixel(
                    160,
                    90,
                    Rgb(colours[i % colours.len()]),
                ))
            })
            .collect();
        let grid = contact_grid(&frames);
        assert_eq!(grid.dimensions(), (GRID_COLS * CELL, GRID_ROWS * CELL));
        for i in 0..GRID_FRAMES as u32 {
            let (cx, cy) = ((i % GRID_COLS) * CELL, (i / GRID_COLS) * CELL);
            // The frame is fitted to the cell's width and centred.
            let centre = grid.get_pixel(cx + CELL / 2, cy + CELL / 2).0;
            let want = colours[i as usize % colours.len()];
            assert!(
                centre.iter().zip(want).all(|(a, b)| a.abs_diff(b) < 8),
                "cell {i}: {centre:?}"
            );
            // Bars above and below a 16:9 frame stay black.
            assert_eq!(grid.get_pixel(cx + CELL / 2, cy + CELL - 2).0, [0, 0, 0]);
            // Its number, in white on the corner box.
            let white = (cx..cx + 60)
                .flat_map(|x| (cy..cy + 50).map(move |y| (x, y)))
                .filter(|&(x, y)| grid.get_pixel(x, y).0 == [255, 255, 255])
                .count();
            assert!(white > 0, "cell {i} has its number");
        }
        // Fewer frames leave the remaining cells black.
        let grid = contact_grid(&frames[..3]);
        assert_eq!(grid.get_pixel(3 * CELL + CELL / 2, CELL / 2).0, [0, 0, 0]);
    }
}
