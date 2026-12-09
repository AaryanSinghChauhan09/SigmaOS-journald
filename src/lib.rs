//! journald — journalctl output parsers (short/iso/json/verbose) and
//! syslog priority mapping, plus backend dispatch to journalctl.
//!
//! Faithful to journalctl(1) output contracts:
//! - `-o short`: `Mon DD HH:MM:SS host identifier[pid]: message`
//! - `-o short-iso`/`short-precise`: ISO-8601 timestamps
//! - `-o json`: one JSON object per entry (MESSAGE, PRIORITY, _PID…)
//! - syslog `<PRI>` decoding: facility*8 + severity
#![forbid(unsafe_code)]
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Command, ExitStatus};

/// Locate a backend binary on PATH or in sbin dirs.
pub fn find_backend(name: &str) -> Option<String> {
    let mut cands = vec![name.to_string()];
    for d in [
        "/usr/sbin",
        "/sbin",
        "/usr/bin",
        "/usr/local/sbin",
        "/usr/local/bin",
    ] {
        cands.push(format!("{d}/{name}"));
    }
    cands.into_iter().find(|c| PathBuf::from(c).exists())
}

/// Run backend with args.
pub fn run_backend(name: &str, args: &[OsString]) -> std::io::Result<Option<ExitStatus>> {
    match find_backend(name) {
        Some(b) => Ok(Some(Command::new(b).args(args).status()?)),
        None => Ok(None),
    }
}

// ---------- syslog priority ----------

/// Syslog severity (PRIORITY 0-7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Emergency = 0,
    Alert = 1,
    Critical = 2,
    Error = 3,
    Warning = 4,
    Notice = 5,
    Info = 6,
    Debug = 7,
}

impl Severity {
    pub fn from_priority(p: u8) -> Option<Self> {
        Some(match p {
            0 => Self::Emergency,
            1 => Self::Alert,
            2 => Self::Critical,
            3 => Self::Error,
            4 => Self::Warning,
            5 => Self::Notice,
            6 => Self::Info,
            7 => Self::Debug,
            _ => return None,
        })
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Emergency => "emerg",
            Self::Alert => "alert",
            Self::Critical => "crit",
            Self::Error => "err",
            Self::Warning => "warning",
            Self::Notice => "notice",
            Self::Info => "info",
            Self::Debug => "debug",
        }
    }
}

/// Decode `<PRI>` value → (facility, severity).
/// facility = pri / 8, severity = pri % 8.
pub fn decode_pri(pri: u8) -> (u8, Severity) {
    let sev = Severity::from_priority(pri % 8).unwrap_or(Severity::Debug);
    (pri / 8, sev)
}

// ---------- journal entry ----------

/// A parsed journal entry (common fields across output formats).
#[derive(Debug, Clone, Default)]
pub struct JournalEntry {
    /// Raw timestamp text as printed.
    pub timestamp: String,
    /// Hostname field.
    pub host: String,
    /// Syslog identifier (unit/script name, e.g. "sshd" or "systemd").
    pub identifier: String,
    /// PID inside `identifier[pid]` brackets.
    pub pid: Option<u32>,
    /// Message body.
    pub message: String,
    /// All extra fields for json/verbose output.
    pub fields: BTreeMap<String, String>,
    /// Syslog priority if known (json PRIORITY or <pri> in message).
    pub priority: Option<u8>,
}

impl JournalEntry {
    /// Decoded severity when priority present.
    pub fn severity(&self) -> Option<Severity> {
        self.priority.and_then(|p| Severity::from_priority(p % 8))
    }
}

// ---------- short format ----------

/// Parse `journalctl -o short` line:
/// `Nov 20 14:23:01 myhost sshd[1234]: Accepted password for alice`
/// Timestamp is 3 space-separated tokens: Mon DD HH:MM:SS (or with
/// year in some locales — we accept 3 tokens before host).
pub fn parse_short_line(line: &str) -> Option<JournalEntry> {
    // timestamp = first 3 tokens
    let mut it = line.splitn(5, ' ');
    let (Some(m1), Some(m2), Some(m3), Some(host), Some(rest)) =
        (it.next(), it.next(), it.next(), it.next(), it.next())
    else {
        return None;
    };
    // validate timestamp-ish: m3 should contain ':'
    if !m3.contains(':') {
        return None;
    }
    let timestamp = format!("{m1} {m2} {m3}");
    // rest = "identifier[pid]: message" or "identifier: message"
    let (identifier, pid, message) = split_ident(rest);
    Some(JournalEntry {
        timestamp,
        host: host.to_string(),
        identifier,
        pid,
        message,
        ..Default::default()
    })
}

/// Split `ident[pid]: msg` or `ident: msg`.
fn split_ident(rest: &str) -> (String, Option<u32>, String) {
    let rest = rest.trim_start();
    // find first ": " that ends the identifier — identifier may contain
    // brackets but not ": " typically; use first ':' followed by space/end
    let Some(colon) = rest.find(':') else {
        return (rest.to_string(), None, String::new());
    };
    let ident = rest[..colon].trim();
    let msg = rest[colon + 1..].trim().to_string();
    // extract [pid]
    let (name, pid) = if let Some(open) = ident.rfind('[') {
        if ident.ends_with(']') {
            let inner = &ident[open + 1..ident.len() - 1];
            (ident[..open].to_string(), inner.parse().ok())
        } else {
            (ident.to_string(), None)
        }
    } else {
        (ident.to_string(), None)
    };
    (name, pid, msg)
}

// ---------- ISO format ----------

/// `journalctl -o short-iso`: `2024-11-20T14:23:01+0000 host ident[pid]: msg`
pub fn parse_iso_line(line: &str) -> Option<JournalEntry> {
    // timestamp is one token ending before host
    let mut it = line.splitn(4, ' ');
    let (Some(ts), Some(host), Some(ident_part), Some(msg)) =
        (it.next(), it.next(), it.next(), it.next())
    else {
        return None;
    };
    // timestamp must look ISO: contains 'T' and '-'
    if !ts.contains('T') {
        return None;
    }
    let (identifier, pid, _) = split_ident(&format!("{ident_part} {msg}"));
    Some(JournalEntry {
        timestamp: ts.to_string(),
        host: host.to_string(),
        identifier,
        pid,
        message: msg.to_string(),
        ..Default::default()
    })
}

// ---------- JSON lines ----------

/// Minimal JSON string-value extractor for flat objects.
/// journalctl -o json emits one JSON object per line with string
/// values only (MESSAGE may contain escapes).
fn json_get(obj: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\"");
    let pos = obj.find(&pat)?;
    let rest = &obj[pos + pat.len()..];
    let rest = rest.trim_start().strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    // scan for unescaped closing quote
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(n) = chars.next() {
                    out.push(match n {
                        'n' => '\n',
                        't' => '\t',
                        'r' => '\r',
                        '"' => '"',
                        '\\' => '\\',
                        '/' => '/',
                        _ => n,
                    });
                }
            }
            '"' => return Some(out),
            _ => out.push(c),
        }
    }
    None
}

/// Parse `journalctl -o json` output (JSONL).
pub fn parse_json_lines(output: &str) -> Vec<JournalEntry> {
    output
        .lines()
        .filter(|l| l.trim_start().starts_with('{'))
        .filter_map(|line| {
            let fields: BTreeMap<String, String> = [
                "__REALTIME_TIMESTAMP",
                "_HOSTNAME",
                "SYSLOG_IDENTIFIER",
                "_SYSTEMD_UNIT",
                "MESSAGE",
                "PRIORITY",
                "_PID",
                "CODE_FILE",
            ]
            .iter()
            .filter_map(|k| json_get(line, k).map(|v| (k.to_string(), v)))
            .collect();
            if fields.is_empty() {
                return None;
            }
            let identifier = fields
                .get("SYSLOG_IDENTIFIER")
                .or_else(|| fields.get("_SYSTEMD_UNIT"))
                .cloned()
                .unwrap_or_default();
            let priority = fields.get("PRIORITY").and_then(|v| v.parse().ok());
            Some(JournalEntry {
                timestamp: fields
                    .get("__REALTIME_TIMESTAMP")
                    .cloned()
                    .unwrap_or_default(),
                host: fields.get("_HOSTNAME").cloned().unwrap_or_default(),
                identifier,
                pid: fields.get("_PID").and_then(|v| v.parse().ok()),
                message: fields.get("MESSAGE").cloned().unwrap_or_default(),
                priority,
                fields,
            })
        })
        .collect()
}

/// `journalctl --output=verbose` blocks: `KEY=value` lines separated
/// by blank lines.
pub fn parse_verbose(output: &str) -> Vec<JournalEntry> {
    let mut entries = Vec::new();
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    for line in output.lines() {
        if line.trim().is_empty() {
            if !fields.is_empty() {
                entries.push(entry_from_fields(&fields));
                fields.clear();
            }
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            fields.insert(k.to_string(), v.to_string());
        }
    }
    if !fields.is_empty() {
        entries.push(entry_from_fields(&fields));
    }
    entries
}

fn entry_from_fields(f: &BTreeMap<String, String>) -> JournalEntry {
    JournalEntry {
        timestamp: f.get("__REALTIME_TIMESTAMP").cloned().unwrap_or_default(),
        host: f.get("_HOSTNAME").cloned().unwrap_or_default(),
        identifier: f
            .get("SYSLOG_IDENTIFIER")
            .or_else(|| f.get("_SYSTEMD_UNIT"))
            .cloned()
            .unwrap_or_default(),
        pid: f.get("_PID").and_then(|v| v.parse().ok()),
        message: f.get("MESSAGE").cloned().unwrap_or_default(),
        priority: f.get("PRIORITY").and_then(|v| v.parse().ok()),
        fields: f.clone(),
    }
}

/// Auto-detect format and parse whole output.
pub fn parse_auto(output: &str) -> Vec<JournalEntry> {
    let trimmed = output.trim_start();
    if trimmed.starts_with('{') {
        parse_json_lines(output)
    } else if trimmed.contains('\n') && output.lines().any(|l| l.contains("MESSAGE=")) {
        parse_verbose(output)
    } else if trimmed.contains('T') && trimmed.contains(" +")
        || trimmed.contains('T') && trimmed.contains('+')
    {
        output.lines().filter_map(parse_iso_line).collect()
    } else {
        output.lines().filter_map(parse_short_line).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_pri() {
        assert_eq!(decode_pri(2), (0, Severity::Critical)); // kern.crit
        assert_eq!(decode_pri(3), (0, Severity::Error)); // kern.err
        assert_eq!(decode_pri(165), (20, Severity::Notice)); // 165/8=20, 165%8=5
        assert_eq!(decode_pri(14).1, Severity::Info); // 14%8=6 → info
    }

    #[test]
    fn parses_short() {
        let e = parse_short_line("Nov 20 14:23:01 myhost sshd[1234]: Accepted password for alice")
            .unwrap();
        assert_eq!(e.timestamp, "Nov 20 14:23:01");
        assert_eq!(e.host, "myhost");
        assert_eq!(e.identifier, "sshd");
        assert_eq!(e.pid, Some(1234));
        assert_eq!(e.message, "Accepted password for alice");
    }

    #[test]
    fn parses_short_no_pid() {
        let e = parse_short_line("Nov 20 14:23:01 myhost kernel: Linux version 6.1").unwrap();
        assert_eq!(e.identifier, "kernel");
        assert_eq!(e.pid, None);
    }

    #[test]
    fn parses_iso() {
        let e = parse_iso_line("2024-11-20T14:23:01+0000 myhost systemd[1]: Started foo.service")
            .unwrap();
        assert_eq!(e.timestamp, "2024-11-20T14:23:01+0000");
        assert_eq!(e.identifier, "systemd");
        assert_eq!(e.pid, Some(1));
        assert_eq!(e.message, "Started foo.service");
    }

    #[test]
    fn parses_json_lines() {
        let out = "{\"__REALTIME_TIMESTAMP\":\"1732100000000000\",\"_HOSTNAME\":\"myhost\",\"SYSLOG_IDENTIFIER\":\"cron\",\"MESSAGE\":\"job ran\",\"PRIORITY\":\"6\",\"_PID\":\"4321\"}\n";
        let entries = parse_json_lines(out);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].identifier, "cron");
        assert_eq!(entries[0].message, "job ran");
        assert_eq!(entries[0].severity(), Some(Severity::Info));
    }

    #[test]
    fn parses_verbose() {
        let out = "__REALTIME_TIMESTAMP=1732100000000000\n_HOSTNAME=myhost\nSYSLOG_IDENTIFIER=sshd\nMESSAGE=hello\nPRIORITY=4\n\n__REALTIME_TIMESTAMP=1732100000000001\n_HOSTNAME=myhost\nSYSLOG_IDENTIFIER=cron\nMESSAGE=bye\nPRIORITY=6\n";
        let entries = parse_verbose(out);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].message, "hello");
        assert_eq!(entries[0].severity(), Some(Severity::Warning));
        assert_eq!(entries[1].identifier, "cron");
    }

    #[test]
    fn auto_detects() {
        let short = "Nov 20 14:23:01 h id: msg\n";
        assert_eq!(parse_auto(short).len(), 1);
        let iso = "2024-11-20T14:23:01+0000 h id: msg\n";
        assert_eq!(parse_auto(iso).len(), 1);
    }
}
