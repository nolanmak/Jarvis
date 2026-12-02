//! `augmentagent crm mcp` — stdio MCP server over the wiki CRM (#2798).
//!
//! Lets Claude Code, Codex and Jarvis use the CRM through typed tools instead
//! of editing markdown. Reads and writes go through [`crate::crm_contacts`],
//! so the write rules live in one place: only `tags_user:` and the
//! `## Notes` / `## Interactions` sections are ever written, and only on
//! pages that already exist.
//!
//! The server is [`Audience::Shared`] unless started with the explicit owner
//! flag: then, and only then, `romantic` appears in results and in the
//! `set_tags` enum.

use std::io::{self, BufRead, Read, Write};
use std::path::PathBuf;

use chrono::NaiveDate;
use serde_json::{json, Value};

use crate::crm_contacts::{
    self, append_interaction, append_note, drifting, load_contacts, parse_contact, search,
    set_tags_user, Audience, CrmError, SearchQuery, STRONG_STRENGTH, TAG_VOCABULARY,
};
use crate::roles::ROLE_VOCABULARY;
use crate::touch::{emit, TouchEvent, TouchKind, SEARCH_HIT_TOUCH_CAP};

const FRAME_LIMIT: u64 = 1 << 20;
const DEFAULT_LIMIT: usize = 25;
const MAX_LIMIT: usize = 200;

/// The six tool schemas. The tag enum includes `romantic` only for the owner.
pub fn tool_schemas(audience: Audience) -> Vec<Value> {
    let tags: Vec<&str> = TAG_VOCABULARY
        .iter()
        .copied()
        .filter(|t| audience == Audience::Owner || *t != crm_contacts::ROMANTIC)
        .collect();
    let tag_array = json!({"type":"array","items":{"type":"string","enum":tags}});
    let slug = json!({"type":"string","description":"Person page slug (file name under wiki/people without .md)."});
    vec![
        json!({
            "name": "search_people",
            "description": "Search CRM contacts by name, slug, topic, identity, tag or role. Results are strongest relationship first.",
            "inputSchema": {"type":"object","properties":{
                "query": {"type":"string","description":"Text to match; empty string lists everyone."},
                "tags": tag_array,
                "role": {"type":"string","enum":ROLE_VOCABULARY,"description":"What the person does (roles:), independent of relationship tags."},
                "min_strength": {"type":"number","minimum":0,"maximum":100,"description":"Minimum relationship strength (0-100)."},
                "limit": {"type":"integer","minimum":1,"maximum":MAX_LIMIT}
            },"required":["query"]}
        }),
        json!({
            "name": "get_person",
            "description": "Full CRM record for one person: tags, roles, strength, cadence, identities, events, notes, interactions and the page text.",
            "inputSchema": {"type":"object","properties":{"slug": slug},"required":["slug"]}
        }),
        json!({
            "name": "list_drifting",
            "description": "Strong contacts who have gone quiet: no contact for `days` (default: the contact's cadence, else 30).",
            "inputSchema": {"type":"object","properties":{
                "days": {"type":"integer","minimum":1},
                "min_strength": {"type":"number","minimum":0,"maximum":100,"description":"Default 40."},
                "limit": {"type":"integer","minimum":1,"maximum":MAX_LIMIT}
            },"required":[]}
        }),
        json!({
            "name": "set_tags",
            "description": "Set the owner's tags for a person (tags_user, which override classifier tags). Replaces the whole list.",
            "inputSchema": {"type":"object","properties":{"slug": slug,"tags_user": tag_array},"required":["slug","tags_user"]}
        }),
        json!({
            "name": "add_note",
            "description": "Append a dated one-line note to the person's ## Notes section.",
            "inputSchema": {"type":"object","properties":{"slug": slug,"text":{"type":"string","minLength":1}},"required":["slug","text"]}
        }),
        json!({
            "name": "log_interaction",
            "description": "Record an interaction (call, coffee, meeting, ...) on a date in the person's ## Interactions section. Resets drifting.",
            "inputSchema": {"type":"object","properties":{
                "slug": slug,
                "kind": {"type":"string","description":"Short word: call, text, email, meeting, coffee, event, ..."},
                "date": {"type":"string","pattern":"^\\d{4}-\\d{2}-\\d{2}$","description":"YYYY-MM-DD"}
            },"required":["slug","kind","date"]}
        }),
    ]
}

pub struct CrmServer {
    wiki_root: PathBuf,
    audience: Audience,
    today: Option<NaiveDate>,
    touch: Option<Box<dyn Fn(TouchEvent) + Send + Sync>>,
}

/// Actor code for touches made through this server (#3094).
pub const CRM_TOUCH_ACTOR: &str = "crm_mcp";

impl CrmServer {
    pub fn new(wiki_root: PathBuf, audience: Audience) -> Self {
        Self {
            wiki_root,
            audience,
            today: None,
            touch: None,
        }
    }

    /// Report page reads, writes and search hits to `sink` (#3094).
    pub fn with_touch_sink(mut self, sink: impl Fn(TouchEvent) + Send + Sync + 'static) -> Self {
        self.touch = Some(Box::new(sink));
        self
    }

    fn touched(&self, slug: &str, kind: TouchKind) {
        if let Some(sink) = &self.touch {
            let path = format!("people/{slug}.md");
            emit(sink.as_ref(), TouchEvent::new(path, kind, CRM_TOUCH_ACTOR));
        }
    }

    /// Pin "today" (tests).
    pub fn with_today(mut self, today: NaiveDate) -> Self {
        self.today = Some(today);
        self
    }

    fn today(&self) -> NaiveDate {
        self.today
            .unwrap_or_else(|| chrono::Local::now().date_naive())
    }

    fn people_dir(&self) -> PathBuf {
        self.wiki_root.join("people")
    }

    /// Answer one JSON-RPC request.
    pub fn dispatch(&self, request: &Value) -> Value {
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let result = match request["method"].as_str().unwrap_or("") {
            "initialize" => json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "jarvis-crm", "version": env!("CARGO_PKG_VERSION")}
            }),
            "ping" => json!({}),
            "tools/list" => json!({"tools": tool_schemas(self.audience)}),
            "tools/call" => {
                let name = request["params"]["name"].as_str().unwrap_or("");
                let empty = json!({});
                let args = request["params"]
                    .get("arguments")
                    .filter(|a| a.is_object())
                    .unwrap_or(&empty);
                match self.call(name, args) {
                    Ok(v) => {
                        json!({"content":[{"type":"text","text":serde_json::to_string_pretty(&v).unwrap_or_default()}]})
                    }
                    Err(e) => json!({"isError":true,"content":[{"type":"text","text":e}]}),
                }
            }
            _ => {
                return json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}})
            }
        };
        json!({"jsonrpc":"2.0","id":id,"result":result})
    }

    fn call(&self, name: &str, args: &Value) -> Result<Value, String> {
        let today = self.today();
        let dir = self.people_dir();
        let err = |e: CrmError| e.to_string();
        let limit = args["limit"]
            .as_u64()
            .map_or(DEFAULT_LIMIT, |l| (l as usize).clamp(1, MAX_LIMIT));
        match name {
            "search_people" => {
                let q = SearchQuery {
                    text: str_arg(args, "query").unwrap_or_default(),
                    tags: string_array(&args["tags"]),
                    role: str_arg(args, "role"),
                    min_strength: args["min_strength"].as_f64(),
                };
                let all = load_contacts(&dir);
                let hits = search(&all, &q, self.audience).map_err(err)?;
                let rows: Vec<_> = hits
                    .iter()
                    .take(limit)
                    .map(|c| c.summary(self.audience, today))
                    .collect();
                for c in hits.iter().take(limit.min(SEARCH_HIT_TOUCH_CAP)) {
                    self.touched(&c.slug, TouchKind::SearchHit);
                }
                Ok(json!({"total": hits.len(), "results": rows}))
            }
            "get_person" => {
                let slug = required(args, "slug")?;
                let path = crm_contacts::page_path(&dir, &slug).map_err(err)?;
                let src = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
                let c = parse_contact(&path, &src).ok_or_else(|| err(CrmError::NotFound(slug)))?;
                self.touched(&c.slug, TouchKind::Read);
                let mut v = serde_json::to_value(c.view(self.audience, today))
                    .map_err(|e| e.to_string())?;
                v["page"] = json!(c.body_excerpt());
                Ok(v)
            }
            "list_drifting" => {
                let days = args["days"].as_i64().filter(|d| *d > 0);
                let min = args["min_strength"].as_f64().unwrap_or(STRONG_STRENGTH);
                let all = load_contacts(&dir);
                let rows: Vec<_> = drifting(&all, today, days, min)
                    .iter()
                    .take(limit)
                    .map(|d| {
                        let mut v = serde_json::to_value(d.contact.summary(self.audience, today))
                            .unwrap_or_default();
                        v["threshold_days"] = json!(d.threshold);
                        v
                    })
                    .collect();
                Ok(json!({"results": rows}))
            }
            "set_tags" => {
                let slug = required(args, "slug")?;
                if !args["tags_user"].is_array() {
                    return Err("tags_user must be an array".into());
                }
                let tags = string_array(&args["tags_user"]);
                let audience = self.audience;
                let path = crm_contacts::update_page(&dir, &slug, |src| {
                    set_tags_user(src, &tags, audience)
                })
                .map_err(err)?;
                self.written(&path, today)
            }
            "add_note" => {
                let slug = required(args, "slug")?;
                let text = required(args, "text")?;
                let date = today.format("%Y-%m-%d").to_string();
                let path =
                    crm_contacts::update_page(&dir, &slug, |src| append_note(src, &date, &text))
                        .map_err(err)?;
                self.written(&path, today)
            }
            "log_interaction" => {
                let slug = required(args, "slug")?;
                let kind = required(args, "kind")?;
                let date = required(args, "date")?;
                let path = crm_contacts::update_page(&dir, &slug, |src| {
                    append_interaction(src, &kind, &date)
                })
                .map_err(err)?;
                self.written(&path, today)
            }
            _ => Err(format!("unknown tool `{name}`")),
        }
    }

    fn written(&self, path: &std::path::Path, today: NaiveDate) -> Result<Value, String> {
        let src = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        let c = parse_contact(path, &src).ok_or("page is no longer a person page")?;
        self.touched(&c.slug, TouchKind::Write);
        Ok(json!({"ok": true, "person": c.summary(self.audience, today)}))
    }

    /// Serve newline-delimited JSON-RPC until EOF. Notifications (no `id`)
    /// get no reply.
    pub fn serve_io(&self, input: &mut impl BufRead, output: &mut impl Write) -> io::Result<()> {
        loop {
            let mut bytes = Vec::new();
            let n = input.take(FRAME_LIMIT + 1).read_until(b'\n', &mut bytes)?;
            if n == 0 {
                return Ok(());
            }
            if n as u64 > FRAME_LIMIT {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "CRM MCP frame too large",
                ));
            }
            if bytes.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let reply = match serde_json::from_slice::<Value>(&bytes) {
                Ok(req) if req.get("id").is_none() => continue,
                Ok(req) => self.dispatch(&req),
                Err(_) => {
                    json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}})
                }
            };
            writeln!(output, "{reply}")?;
            output.flush()?;
        }
    }

    /// Serve on the process's stdin/stdout.
    pub fn serve(&self) -> io::Result<()> {
        self.serve_io(&mut io::stdin().lock(), &mut io::stdout().lock())
    }
}

fn str_arg(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(str::to_string)
}

fn required(args: &Value, key: &str) -> Result<String, String> {
    str_arg(args, key)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("`{key}` is required"))
}

fn string_array(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}
