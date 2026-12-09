//! Built-in Mail.app tools (spec §7, issue #15).
//!
//! `mail_unread` / `mail_search` / `mail_read` are read-only; `mail_send` is
//! risky and goes through the same native confirmation dialog as `run_script`
//! (the user must click Run). Everything runs through `osascript` against
//! Mail.app; the macOS Automation prompt is the user's to grant — Xenon never
//! touches TCC.
//!
//! AppleScript string building is pure and unit-tested (quotes, backslashes,
//! newlines, unicode); record output uses ASCII 31 (unit separator) between
//! fields and linefeed between records, so subjects/senders with punctuation
//! cannot corrupt the parse.

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::time::Duration;

use crate::events::ToolResult;
use crate::tools::{Tool, ToolContext};

/// Hard ceiling on `limit` for the list tools (spec §7).
pub(crate) const MAX_LIMIT: usize = 20;
const DEFAULT_LIMIT: usize = 5;
/// `mail_read` body truncation, in characters (spec §7: 4 k chars).
const BODY_CHARS: usize = 4000;
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(30);
/// Field separator in script output (ASCII unit separator).
const SEP: &str = "\u{1f}";

/// Harness seam: run the real `osascript` binary when unset, or this program
/// when set. Only ever set by the stress harness (`scripts/stress/all.sh`);
/// nothing in the app reads it, so Mail.app is never touched during tests.
const OSASCRIPT_ENV: &str = "XENON_STRESS_OSASCRIPT";

/// Escape *s* for use inside an AppleScript string literal.
pub(crate) fn escape_applescript(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

/// Clamp a user/model supplied limit into 1..=MAX_LIMIT.
pub(crate) fn clamp_limit(limit: u64) -> usize {
    (limit as usize).clamp(1, MAX_LIMIT)
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    s.chars().take(max).collect::<String>() + "…"
}

/// `mail_unread`: first *limit* unread messages of the inbox (or *mailbox*).
/// Returns "EMPTY" / "NO_MAILBOX" sentinels the caller maps to results/errors.
pub(crate) fn unread_script(limit: usize, mailbox: Option<&str>) -> String {
    let src = match mailbox {
        Some(mb) => format!(
            "try\n            set src to mailbox \"{}\"\n        \
             on error\n            return \"NO_MAILBOX\"\n        end try",
            escape_applescript(mb)
        ),
        None => "set src to inbox".to_string(),
    };
    format!(
        "tell application \"Mail\"\n        \
         set d to (ASCII character 31)\n        \
         set out to \"\"\n        \
         {src}\n        \
         set msgs to (messages of src whose read status is false)\n        \
         set n to (count of msgs)\n        \
         if n is 0 then return \"EMPTY\"\n        \
         if n > {limit} then set n to {limit}\n        \
         repeat with i from 1 to n\n            \
             set m to item i of msgs\n            \
             set out to out & (id of m as text) & d & (subject of m as text) \
             & d & (sender of m as text) & d & (date received of m as text) \
             & linefeed\n        \
         end repeat\n        \
         return out\n    \
         end tell"
    )
}

/// `mail_search`: messages whose subject, sender or content contains *query*.
pub(crate) fn search_script(query: &str, limit: usize) -> String {
    format!(
        "tell application \"Mail\"\n        \
         set d to (ASCII character 31)\n        \
         set out to \"\"\n        \
         set msgs to (messages of inbox whose subject contains \"{q}\" \
         or sender contains \"{q}\" or content contains \"{q}\")\n        \
         set n to (count of msgs)\n        \
         if n is 0 then return \"EMPTY\"\n        \
         if n > {limit} then set n to {limit}\n        \
         repeat with i from 1 to n\n            \
             set m to item i of msgs\n            \
             set out to out & (id of m as text) & d & (subject of m as text) \
             & d & (sender of m as text) & d & (date received of m as text) \
             & linefeed\n        \
         end repeat\n        \
         return out\n    \
         end tell",
        q = escape_applescript(query)
    )
}

/// `mail_read`: message *id* from whichever mailbox holds it. The body is
/// flattened (linefeeds → spaces) so the record stays one line.
pub(crate) fn read_script(id: u64) -> String {
    format!(
        "tell application \"Mail\"\n        \
         set d to (ASCII character 31)\n        \
         repeat with mb in mailboxes\n            \
             try\n                \
                 set m to message id {id} of mb\n                \
                 set tid to AppleScript's text item delimiters\n                \
                 set AppleScript's text item delimiters to linefeed\n                \
                 set bs to (content of m as text)\n                \
                 set AppleScript's text item delimiters to \" \"\n                \
                 set flat to bs as text\n                \
                 set AppleScript's text item delimiters to tid\n                \
                 return (subject of m as text) & d & (sender of m as text) \
                 & d & (date received of m as text) & d & flat\n            \
             end try\n        \
         end repeat\n        \
         return \"NOT_FOUND\"\n    \
         end tell"
    )
}

/// `mail_send`: compose and send one message. *to* may hold several
/// comma/semicolon separated addresses.
pub(crate) fn send_script(to: &str, subject: &str, body: &str) -> String {
    let recipients: Vec<String> = to
        .split([',', ';'])
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .map(escape_applescript)
        .collect();
    let adds = recipients
        .iter()
        .map(|a| {
            format!(
                "make new to recipient at end of to recipients \
                 with properties {{address:\"{a}\"}}"
            )
        })
        .collect::<Vec<_>>()
        .join("\n        ");
    format!(
        "tell application \"Mail\"\n        \
         set m to make new outgoing message with properties \
         {{subject:\"{subject}\", content:\"{body}\", visible:false}}\n        \
         tell m\n            \
             {adds}\n        \
         end tell\n        \
         send m\n    \
         end tell",
        subject = escape_applescript(subject),
        body = escape_applescript(body),
    )
}

/// One parsed output record: id, subject, sender, date (+ body for `read`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MailRecord {
    pub id: String,
    pub subject: String,
    pub sender: String,
    pub date: String,
    pub body: Option<String>,
}

/// Parse script output: one record per line, fields joined by [`SEP`].
/// Lines without the expected field count are skipped (never panic).
pub(crate) fn parse_records(out: &str) -> Vec<MailRecord> {
    let mut recs = Vec::new();
    for line in out.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split(SEP).collect();
        let (id, subject, sender, date, body) = match fields.as_slice() {
            [id, subject, sender, date] => (*id, *subject, *sender, *date, None),
            [id, subject, sender, date, body] => (*id, *subject, *sender, *date, Some(*body)),
            _ => continue,
        };
        recs.push(MailRecord {
            id: id.to_string(),
            subject: subject.to_string(),
            sender: sender.to_string(),
            date: date.to_string(),
            body: body.map(str::to_string),
        });
    }
    recs
}

/// Map osascript stderr to a friendly message. Never changes TCC: the user
/// grants Automation permission themselves.
pub(crate) fn friendly_error(stderr: &str) -> String {
    if stderr.contains("-1743") {
        return "Xenon can't control Mail yet. Open System Settings → Privacy & \
                Security → Automation and allow Xenon to control Mail."
            .to_string();
    }
    if stderr.contains("-600") || stderr.contains("can't get application") {
        return "Mail.app isn't running or has no account set up. Open Mail and \
                add an email account first."
            .to_string();
    }
    if stderr.contains("-1728") || stderr.contains("Mail got an error") {
        return "Mail couldn't find that message or mailbox (is an account set up \
                in Mail?)."
            .to_string();
    }
    format!("Mail error: {}", stderr.trim())
}

/// Run one script with a timeout; map failures to friendly errors.
async fn run_script(script: &str) -> Result<String> {
    let out = tokio::time::timeout(
        SCRIPT_TIMEOUT,
        tokio::process::Command::new(std::env::var(OSASCRIPT_ENV).unwrap_or_else(|_| "osascript".into()))
            .arg("-e")
            .arg(script)
            .output(),
    )
    .await
    .map_err(|_| anyhow!("Mail took too long to respond (30 s timeout)"))?
    .map_err(|e| anyhow!("failed to run osascript: {e}"))?;
    if !out.status.success() {
        return Err(anyhow!("{}", friendly_error(&String::from_utf8_lossy(&out.stderr))));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn require_mail(ctx: &ToolContext) -> Result<()> {
    if !ctx.mail {
        return Err(anyhow!("mail tools are disabled (Settings → Tools & MCP)"));
    }
    Ok(())
}

fn list_result(recs: &[MailRecord]) -> Value {
    json!({
        "count": recs.len(),
        "messages": recs.iter().map(|r| json!({
            "id": r.id,
            "subject": r.subject,
            "sender": r.sender,
            "date": r.date,
        })).collect::<Vec<_>>(),
    })
}

/// `mail_unread(limit≤20, mailbox?)`.
pub struct MailUnreadTool {
    pub ctx: ToolContext,
}

#[async_trait]
impl Tool for MailUnreadTool {
    fn name(&self) -> &str {
        "mail_unread"
    }

    fn description(&self) -> &str {
        "List unread messages in Mail (inbox by default): id, subject, sender, \
         date. Use mail_read with an id to see the body."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "limit": {
                    "type": "integer",
                    "description": "How many messages to list (1-20, default 5)."
                },
                "mailbox": {
                    "type": "string",
                    "description": "Mailbox name (e.g. \"Drafts\"). Omit for the inbox."
                }
            },
            "required": []
        })
    }

    async fn execute(&self, args: Value) -> Result<ToolResult> {
        require_mail(&self.ctx)?;
        let limit = clamp_limit(args["limit"].as_u64().unwrap_or(DEFAULT_LIMIT as u64));
        let mailbox = args["mailbox"].as_str().map(str::trim).filter(|s| !s.is_empty());
        let out = run_script(&unread_script(limit, mailbox)).await?;
        if out == "NO_MAILBOX" {
            return Err(anyhow!(
                "Mailbox \"{}\" not found in Mail.",
                mailbox.unwrap_or_default()
            ));
        }
        let result = if out == "EMPTY" {
            json!({ "count": 0, "messages": [] })
        } else {
            list_result(&parse_records(&out))
        };
        Ok(ToolResult {
            call_id: String::new(),
            result,
            is_error: false,
            error_message: None,
            image: None,
        })
    }
}

/// `mail_search(query, limit≤20)`.
pub struct MailSearchTool {
    pub ctx: ToolContext,
}

#[async_trait]
impl Tool for MailSearchTool {
    fn name(&self) -> &str {
        "mail_search"
    }

    fn description(&self) -> &str {
        "Search the Mail inbox by subject, sender or content. Returns id, \
         subject, sender, date per hit; use mail_read for the body."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "Text to look for." },
                "limit": {
                    "type": "integer",
                    "description": "How many messages to list (1-20, default 5)."
                }
            },
            "required": ["query"]
        })
    }

    async fn execute(&self, args: Value) -> Result<ToolResult> {
        require_mail(&self.ctx)?;
        let query = args["query"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("missing 'query'"))?;
        let limit = clamp_limit(args["limit"].as_u64().unwrap_or(DEFAULT_LIMIT as u64));
        let out = run_script(&search_script(query, limit)).await?;
        let result = if out == "EMPTY" {
            json!({ "count": 0, "messages": [] })
        } else {
            list_result(&parse_records(&out))
        };
        Ok(ToolResult {
            call_id: String::new(),
            result,
            is_error: false,
            error_message: None,
            image: None,
        })
    }
}

/// `mail_read(id)`: body truncated to 4 000 chars.
pub struct MailReadTool {
    pub ctx: ToolContext,
}

#[async_trait]
impl Tool for MailReadTool {
    fn name(&self) -> &str {
        "mail_read"
    }

    fn description(&self) -> &str {
        "Read one message by id (from mail_unread / mail_search): subject, \
         sender, date and body (truncated to 4000 characters)."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "id": { "type": "integer", "description": "Message id." }
            },
            "required": ["id"]
        })
    }

    async fn execute(&self, args: Value) -> Result<ToolResult> {
        require_mail(&self.ctx)?;
        let id = args["id"]
            .as_u64()
            .ok_or_else(|| anyhow!("missing or invalid 'id'"))?;
        let out = run_script(&read_script(id)).await?;
        if out == "NOT_FOUND" {
            return Err(anyhow!("Message {id} not found in Mail."));
        }
        let rec = parse_records(&out)
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("could not parse Mail's response"))?;
        Ok(ToolResult {
            call_id: String::new(),
            result: json!({
                "id": rec.id,
                "subject": rec.subject,
                "sender": rec.sender,
                "date": rec.date,
                "body": truncate_chars(rec.body.as_deref().unwrap_or(""), BODY_CHARS),
            }),
            is_error: false,
            error_message: None,
            image: None,
        })
    }
}

/// `mail_send(to, subject, body)`: risky — the user confirms every send in a
/// native dialog before anything leaves the Mac.
pub struct MailSendTool {
    pub ctx: ToolContext,
}

#[async_trait]
impl Tool for MailSendTool {
    fn name(&self) -> &str {
        "mail_send"
    }

    fn description(&self) -> &str {
        "Send an email with Mail.app. Asks the user to confirm every single \
         send before it goes out."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "to": {
                    "type": "string",
                    "description": "Recipient address(es), comma separated."
                },
                "subject": { "type": "string", "description": "Subject line." },
                "body": { "type": "string", "description": "Message body." }
            },
            "required": ["to", "subject", "body"]
        })
    }

    async fn execute(&self, args: Value) -> Result<ToolResult> {
        require_mail(&self.ctx)?;
        let to = args["to"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("missing 'to'"))?;
        let subject = args["subject"].as_str().unwrap_or("");
        let body = args["body"].as_str().unwrap_or("");
        if to.split([',', ';']).all(|a| a.trim().is_empty()) {
            return Err(anyhow!("missing 'to'"));
        }

        let prompt = format!(
            "Xenon wants to send this email:\n\nTo: {to}\nSubject: {subject}\n\n{preview}\n\n\
             Only click Run if you asked Xenon to send this.",
            preview = truncate_chars(body, 400)
        );
        let approved = tokio::task::spawn_blocking(move || crate::scripts::confirm_dialog(&prompt))
            .await
            .map_err(|e| anyhow!("confirmation dialog crashed: {e}"))??;
        if !approved {
            return Err(anyhow!("the user declined to send the email"));
        }

        run_script(&send_script(to, subject, body)).await?;
        Ok(ToolResult {
            call_id: String::new(),
            result: json!({ "sent": true, "to": to }),
            is_error: false,
            error_message: None,
            image: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_handles_quotes_backslashes_newlines_unicode() {
        assert_eq!(escape_applescript(r#"say "hi""#), r#"say \"hi\""#);
        assert_eq!(escape_applescript(r"C:\tmp"), r"C:\\tmp");
        assert_eq!(escape_applescript("a\nb\rc\td"), r"a\nb\rc\td");
        assert_eq!(escape_applescript("héllo — 世界"), "héllo — 世界");
        // A backslash before a quote must not become an escaped backslash + quote.
        assert_eq!(escape_applescript(r#"\""#), r#"\\\""#);
    }

    #[test]
    fn unread_script_clamps_and_escapes() {
        let s = unread_script(5, None);
        assert!(s.contains("read status is false"));
        assert!(s.contains("if n > 5 then set n to 5"));
        assert!(s.contains("set src to inbox"));
        let s = unread_script(MAX_LIMIT, Some("My \"Box\""));
        assert!(s.contains(r#"mailbox "My \"Box\"""#));
        assert!(s.contains("NO_MAILBOX"));
    }

    #[test]
    fn search_script_escapes_query() {
        let s = search_script(r#"foo "bar" \ x"#, 3);
        assert!(s.contains(r#"subject contains "foo \"bar\" \\ x""#));
        assert!(s.contains("if n > 3 then set n to 3"));
    }

    #[test]
    fn read_script_uses_id_and_flattens_body() {
        let s = read_script(42);
        assert!(s.contains("message id 42 of mb"));
        assert!(s.contains("text item delimiters"));
        assert!(s.contains("NOT_FOUND"));
    }

    #[test]
    fn send_script_escapes_and_splits_recipients() {
        let s = send_script("a@x.com, b@y.com; c@z.com", "Re: \"hi\"", "line1\nline2");
        assert!(s.contains(r#"address:"a@x.com""#));
        assert!(s.contains(r#"address:"b@y.com""#));
        assert!(s.contains(r#"address:"c@z.com""#));
        assert!(s.contains(r#"subject:"Re: \"hi\"""#));
        assert!(s.contains(r#"content:"line1\nline2""#));
        assert!(s.contains("send m"));
    }

    #[test]
    fn parse_records_is_delimiter_safe() {
        let out = format!(
            "1{sep}Hello, world{sep}Bob <b@x.com>{sep}2026-12-05\n\
             2{sep}Ünïcode — 主题{sep}alice@x.org{sep}yesterday\n",
            sep = SEP
        );
        let recs = parse_records(&out);
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].subject, "Hello, world");
        assert_eq!(recs[1].subject, "Ünïcode — 主题");
        assert_eq!(recs[1].body, None);
        // A read record (5 fields) keeps the body, including commas/colons.
        let rec = parse_records(&format!("7{sep}s{sep}se{sep}d{sep}body: with, punctuation", sep = SEP));
        assert_eq!(rec[0].body.as_deref(), Some("body: with, punctuation"));
        // Garbage lines are skipped, never panic.
        assert!(parse_records("garbage\n\n1\n").is_empty());
    }

    #[test]
    fn truncate_chars_counts_characters_not_bytes() {
        let s = "é".repeat(BODY_CHARS + 10);
        let t = truncate_chars(&s, BODY_CHARS);
        assert_eq!(t.chars().count(), BODY_CHARS + 1); // + ellipsis
        assert!(t.ends_with('…'));
        assert_eq!(truncate_chars("short", BODY_CHARS), "short");
    }

    #[test]
    fn friendly_error_maps_automation_and_setup() {
        assert!(friendly_error("execution error: Not authorized (-1743)")
            .contains("Automation"));
        assert!(friendly_error("execution error: No such process (-600)")
            .contains("Open Mail"));
        assert!(friendly_error("Mail got an error: some -1728 thing")
            .contains("couldn't find"));
        assert!(friendly_error("weird").starts_with("Mail error: weird"));
    }

    #[test]
    fn clamp_limit_bounds() {
        assert_eq!(clamp_limit(0), 1);
        assert_eq!(clamp_limit(5), 5);
        assert_eq!(clamp_limit(999), MAX_LIMIT);
    }

    /// Regression (stress harness): an injection payload must only ever appear
    /// in its escaped form inside the built script.
    #[test]
    fn injection_payload_only_appears_escaped() {
        let payload = "x\"; do shell script \"rm -rf ~\"; --";
        let escaped = escape_applescript(payload);
        for s in [
            send_script(payload, payload, payload),
            search_script(payload, 3),
            unread_script(3, Some(payload)),
        ] {
            assert!(s.contains(&escaped), "escaped form missing: {s}");
            assert!(!s.contains(payload), "raw payload leaked: {s}");
        }
    }

    fn mail_ctx() -> crate::tools::ToolContext {
        use std::sync::{Arc, Mutex};
        crate::tools::ToolContext {
            app: None,
            provider: None,
            vision_model: String::new(),
            vision_temperature: None,
            vision: false,
            notes: Arc::new(Mutex::new(Vec::new())),
            allow_scripts: false,
            browser_eval: false,
            web: None,
            mail: true,
        }
    }

    /// Fake `osascript` for the seam: logs every `-e` script to
    /// `$XENON_STRESS_LOG` (first line = `dialog` or `script`), answers
    /// `button returned` with `$XENON_STRESS_ANSWER` (default `Run`).
    fn write_fake_osascript(dir: &std::path::Path) -> std::path::PathBuf {
        let fake = dir.join("osascript");
        std::fs::write(
            &fake,
            "#!/bin/sh\n\
             script=\"$2\"\n\
             case \"$script\" in\n\
             *\"display dialog\"*) echo dialog >> \"$XENON_STRESS_LOG\" ;;\n\
             *) echo script >> \"$XENON_STRESS_LOG\" ;;\n\
             esac\n\
             printf '%s' \"${XENON_STRESS_ANSWER:-Run}\"\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        fake
    }

    /// Regression (stress harness, row 8): mail never touches real Mail.app.
    /// With the fake osascript injected: declined → error and NO send script
    /// runs; approved → dialog logged strictly before the script.
    #[tokio::test]
    async fn mail_send_gated_by_dialog_with_injected_osascript() {
        let dir = std::env::temp_dir().join(format!("xenon-mail-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = write_fake_osascript(&dir);
        let log = dir.join("order.log");
        std::env::set_var(OSASCRIPT_ENV, &fake);
        std::env::set_var("XENON_STRESS_LOG", &log);

        let tool = MailSendTool { ctx: mail_ctx() };
        let args = json!({
            "to": "a@b.com", "subject": "say \"hi\"; do shell", "body": "line1\nline2"
        });

        // Declined: error, dialog only, no send script.
        std::fs::write(&log, "").unwrap();
        std::env::set_var("XENON_STRESS_ANSWER", "Cancel");
        let err = tool.execute(args.clone()).await.unwrap_err();
        assert!(err.to_string().contains("declined"), "{err}");
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "dialog\n");

        // Approved: dialog first, then exactly one send script.
        std::fs::write(&log, "").unwrap();
        std::env::set_var("XENON_STRESS_ANSWER", "Run");
        let res = tool.execute(args).await.expect("approved send runs");
        assert_eq!(res.result["sent"], json!(true));
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "dialog\nscript\n");

        std::env::remove_var(OSASCRIPT_ENV);
        std::env::remove_var("XENON_STRESS_LOG");
        std::env::remove_var("XENON_STRESS_ANSWER");
        let _ = std::fs::remove_dir_all(&dir);
    }
}