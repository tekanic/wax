//! Live IMAP access for the spike. Read-only: message bodies are fetched
//! with BODY.PEEK, so nothing is marked read on the server.
//!
//! Logging in is per account (see accounts.rs): Sign in with Google, or
//! the older app password kept in the Keychain (service "gpui-mail").

use crate::Locked;
use crate::model::Envelope;
use anyhow::{anyhow, bail, Result};
use io_email::client::EmailClientStd;
use pimalaya_stream::tls::Tls;
use std::process::Command;
use url::Url;

pub const DRAFTS: &str = "[Gmail]/Drafts";
pub const TRASH: &str = "[Gmail]/Trash";
pub const SPAM: &str = "[Gmail]/Spam";
pub const STARRED: &str = "[Gmail]/Starred";
pub const IMPORTANT: &str = "[Gmail]/Important";
pub const INBOX: &str = "INBOX";
pub const SENT: &str = "[Gmail]/Sent Mail";
pub const ALL_MAIL: &str = "[Gmail]/All Mail";
pub const KEYCHAIN_SERVICE: &str = "gpui-mail";

pub fn keychain_password(account: &str) -> Result<String> {
    let out = Command::new("security")
        .args(["find-generic-password", "-s", KEYCHAIN_SERVICE, "-a", account, "-w"])
        .output()?;
    if !out.status.success() {
        return Err(anyhow!(
            "No app password in Keychain (service \"{KEYCHAIN_SERVICE}\", account {account})"
        ));
    }
    // Google shows app passwords as four groups; spaces are optional.
    Ok(String::from_utf8(out.stdout)?.trim().replace(' ', ""))
}

/// MESSAGES and UNSEEN from a `* STATUS name (MESSAGES n UNSEEN m)` line.
/// Reads the last parenthesised group, so a folder named "MESSAGES" is fine.
pub fn parse_status_counts(text: &str) -> Option<(u64, u64)> {
    let line = text.lines().find(|l| l.starts_with("* STATUS "))?;
    let inner = line[line.rfind('(')? + 1..].trim_end().trim_end_matches(')');
    let words: Vec<&str> = inner.split_whitespace().collect();
    let get = |key: &str| words.windows(2).find(|w| w[0].eq_ignore_ascii_case(key))?.get(1)?.parse().ok();
    Some((get("MESSAGES")?, get("UNSEEN")?))
}

#[cfg(test)]
mod status_tests {
    #[test]
    fn reads_status_counts() {
        let t = "* STATUS \"Screened Out\" (MESSAGES 3969 UNSEEN 77)\r\ngm3 OK Success\r\n";
        assert_eq!(super::parse_status_counts(t), Some((3969, 77)));
        let t = "* STATUS \"MESSAGES (old)\" (MESSAGES 5 UNSEEN 0)\r\n";
        assert_eq!(super::parse_status_counts(t), Some((5, 0)));
    }
}

#[derive(Clone, Copy, Debug)]
pub struct MailboxStatus {
    pub uid_validity: u64,
    pub uid_next: u64,
    pub exists: u64,
}

/// Log in to `account`'s IMAP server. Gmail sometimes takes longer than
/// the connection's 5 s read limit to answer a sign-in; a sign-in that
/// didn't finish changed nothing, so it's simply tried again (3 tries).
fn login(account: &str) -> Result<EmailClientStd> {
    let mut last = None;
    for attempt in 0..3 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(1500 * attempt));
        }
        let url = Url::parse(crate::accounts::imap_url(account))?;
        let sasl = crate::accounts::sasl(account)?;
        match EmailClientStd::new().connect_imap(&url, &Tls::default(), false, Some(sasl), None) {
            Ok(c) => return Ok(c),
            Err(e) => {
                let text = e.to_string();
                let slow = text.contains("os error 35") || text.contains("temporarily unavailable") || text.contains("timed out");
                last = Some(anyhow!("IMAP login failed: {text}"));
                if !slow {
                    break;
                }
            }
        }
    }
    Err(last.unwrap_or_else(|| anyhow!("IMAP login failed")))
}

/// Most connections the app keeps open to one account at once. Gmail allows
/// about 15 per account across all your mail apps (phone, Thunderbird…);
/// staying well under it leaves room for them.
pub const MAX_CONNECTIONS: usize = 4;

fn open_counts() -> &'static std::sync::Mutex<std::collections::HashMap<String, usize>> {
    static C: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, usize>>> = std::sync::OnceLock::new();
    C.get_or_init(Default::default)
}

/// Connections open to `account` right now.
pub fn open_connections(account: &str) -> usize {
    open_counts().locked().get(&account.to_lowercase()).copied().unwrap_or(0)
}

/// Holds one of an account's connection slots; gives it back when dropped.
struct Slot(String);

impl Slot {
    fn take(account: &str) -> Result<Slot> {
        let key = account.to_lowercase();
        let mut c = open_counts().locked();
        let n = c.entry(key.clone()).or_insert(0);
        if *n >= MAX_CONNECTIONS {
            return Err(anyhow!("Wax already has {MAX_CONNECTIONS} connections open to {account}; trying again shortly"));
        }
        *n += 1;
        Ok(Slot(key))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(n) = open_counts().locked().get_mut(&self.0) {
            *n = n.saturating_sub(1);
        }
    }
}

pub struct Session {
    client: EmailClientStd,
    _slot: Slot,
    /// Gmail's own folders as this account's server names them.
    names: crate::folders::Names,
    /// The account it's logged in to; stamped on every message it returns.
    pub account: String,
    /// A command was sent and its reply wasn't read to the end.
    out_of_step: bool,
}

impl Session {
    /// Log in again on a fresh connection (same account).
    fn reconnect(&mut self) -> Result<()> {
        // Same slot: the dead connection is replaced, not added to.
        self.client = login(&self.account)?;
        self.out_of_step = false;
        Ok(())
    }

    /// Log in again if an earlier command was cut off before its reply
    /// ended: the rest of that reply would otherwise be read as the answer
    /// to the next command.
    fn back_in_step(&mut self) -> Result<()> {
        if self.out_of_step {
            self.reconnect()?;
        }
        Ok(())
    }

    /// Run `f`; if the server had dropped the connection (idle timeout,
    /// sleep, Wi-Fi, an expired sign-in), log in again and run it once more.
    fn retry<T>(&mut self, mut f: impl FnMut(&mut Self) -> Result<T>) -> Result<T> {
        self.back_in_step()?;
        match f(self) {
            Err(e) if is_dropped(&e) => {
                self.reconnect()?;
                f(self)
            }
            other => other,
        }
    }

    fn retry_safe<T>(&mut self, mut f: impl FnMut(&mut Self) -> Result<T>) -> Result<T> {
        self.back_in_step()?;
        match f(self) {
            Err(e) if is_dropped(&e) || is_interrupted(&e) => {
                self.reconnect()?;
                f(self)
            }
            other => other,
        }
    }

    fn stamp(&self, mut list: Vec<Envelope>) -> Vec<Envelope> {
        let a: gpui_kit::SharedString = self.account.clone().into();
        for e in &mut list {
            e.account = a.clone();
        }
        list
    }

    pub fn connect(account: &str) -> Result<Self> {
        if crate::demo::on() {
            anyhow::bail!("demo mode stays offline");
        }
        let slot = Slot::take(account)?;
        let client = login(account)?;
        let mut session = Self { client, _slot: slot, account: account.to_lowercase(), out_of_step: false, names: Default::default() };
        // Without the list the English names are used, as before.
        if let Ok(list) = session.raw(&["LIST \"\" \"*\"".to_string()]) {
            session.names = crate::folders::Names::from_list(&String::from_utf8_lossy(&list));
        }
        Ok(session)
    }

    /// A folder or label as a quoted IMAP argument: the server's name for
    /// it, in modified UTF-7.
    fn mbox(&self, name: &str) -> String {
        imap_mailbox(self.names.on_server(name))
    }

    /// Mailbox names, INBOX first, Gmail's virtual folders after.
    pub fn mailboxes(&mut self) -> Result<Vec<String>> {
        self.retry_safe(|s| s.mailboxes_once())
    }

    fn mailboxes_once(&mut self) -> Result<Vec<String>> {
        let parents = self.names.parents();
        let mut names: Vec<String> = self
            .client
            .list_mailboxes(false)
            .map_err(|e| anyhow!("{e}"))?
            .into_iter()
            .map(|m| if m.name.eq_ignore_ascii_case("INBOX") { "INBOX".to_string() } else { self.names.in_app(m.name) })
            .filter(|n| n != "[Gmail]" && !parents.contains(n))
            .collect();
        names.sort_by_key(|n| (!n.eq_ignore_ascii_case("INBOX"), n.starts_with("[Gmail]"), n.to_lowercase()));
        Ok(names)
    }

    /// The most recent `count` envelopes, newest first.
    pub fn envelopes(&mut self, mailbox: &str, count: u32) -> Result<Vec<Envelope>> {
        let list = self.envelopes_unstamped(mailbox, count)?;
        Ok(self.stamp(list))
    }

    fn envelopes_unstamped(&mut self, mailbox: &str, count: u32) -> Result<Vec<Envelope>> {
        self.retry_safe(|s| s.envelopes_unstamped_once(mailbox, count))
    }

    fn envelopes_unstamped_once(&mut self, mailbox: &str, count: u32) -> Result<Vec<Envelope>> {
        let mut list = self
            .client
            .list_envelopes(self.names.on_server(mailbox), Some(1), Some(count), false)
            .map_err(|e| anyhow!("{e}"))?;
        list.sort_by(|a, b| b.date.cmp(&a.date));
        let mut out: Vec<Envelope> = list.into_iter().map(|e| to_model(mailbox, e)).collect();
        self.annotate_labels(mailbox, &mut out)?;
        Ok(out)
    }

    /// Page `page` (1 = newest) of `size` envelopes, newest first.
    pub fn envelopes_page(&mut self, mailbox: &str, page: u32, size: u32) -> Result<Vec<Envelope>> {
        let list = self.envelopes_page_unstamped(mailbox, page, size)?;
        Ok(self.stamp(list))
    }

    fn envelopes_page_unstamped(&mut self, mailbox: &str, page: u32, size: u32) -> Result<Vec<Envelope>> {
        self.retry_safe(|s| s.envelopes_page_unstamped_once(mailbox, page, size))
    }

    fn envelopes_page_unstamped_once(&mut self, mailbox: &str, page: u32, size: u32) -> Result<Vec<Envelope>> {
        let mut list = self
            .client
            .list_envelopes(self.names.on_server(mailbox), Some(page), Some(size), false)
            .map_err(|e| anyhow!("{e}"))?;
        list.sort_by(|a, b| b.date.cmp(&a.date));
        let mut out: Vec<Envelope> = list.into_iter().map(|e| to_model(mailbox, e)).collect();
        self.annotate_labels(mailbox, &mut out)?;
        Ok(out)
    }

    /// Fill in Gmail's Important label and conversation id, which the
    /// generic envelope listing doesn't carry.
    fn annotate_labels(&mut self, mailbox: &str, list: &mut [Envelope]) -> Result<()> {
        if list.is_empty() {
            return Ok(());
        }
        let ids: Vec<&str> = list.iter().map(|e| e.id.as_str()).collect();
        let bytes = self.raw(&[
            format!("EXAMINE {}", self.mbox(mailbox)),
            format!("UID FETCH {} (UID X-GM-LABELS X-GM-THRID)", ids.join(",")),
        ])?;
        let text = String::from_utf8_lossy(&bytes);
        let mut found: std::collections::HashMap<String, (bool, Option<String>)> = Default::default();
        for l in text.lines().filter(|l| l.starts_with("* ") && l.contains(" FETCH ")) {
            let Some(at) = l.find("UID ").map(|i| i + 4) else { continue };
            let uid: String = l[at..].chars().take_while(|c| c.is_ascii_digit()).collect();
            found.insert(uid, (l.contains("\\Important"), thread_id(l)));
        }
        let all_important = mailbox.eq_ignore_ascii_case(IMPORTANT);
        for e in list.iter_mut() {
            if let Some((important, thread)) = found.get(&e.id) {
                e.important = all_important || *important;
                e.thread = thread.clone();
            }
        }
        Ok(())
    }

    pub fn uids_by_message_id(&mut self, mailbox: &str, message_id: &str) -> Result<Vec<String>> {
        self.retry_safe(|s| s.uids_by_message_id_once(mailbox, message_id))
    }

    fn uids_by_message_id_once(&mut self, mailbox: &str, message_id: &str) -> Result<Vec<String>> {
        if !findable_message_id(message_id) {
            return Ok(Vec::new());
        }
        let id = message_id.trim().trim_start_matches('<').trim_end_matches('>');
        let found = self.raw(&[format!("EXAMINE {}", self.mbox(mailbox)), format!("UID SEARCH X-GM-RAW {}", imap_quote(&format!("rfc822msgid:{id}")))])?;
        let text = String::from_utf8_lossy(&found);
        Ok(text
            .lines()
            .filter_map(|l| l.strip_prefix("* SEARCH"))
            .flat_map(|rest| rest.split_whitespace().map(str::to_string).collect::<Vec<_>>())
            .collect())
    }

    /// A conversation's messages from All Mail (your replies included),
    /// headers only, newest `limit`.
    pub fn thread(&mut self, thread: &str, limit: usize) -> Result<Vec<Envelope>> {
        let list = self.retry_safe(|s| s.thread_once(thread, limit))?;
        Ok(self.stamp(list))
    }

    fn thread_once(&mut self, thread: &str, limit: usize) -> Result<Vec<Envelope>> {
        if !thread.chars().all(|c| c.is_ascii_digit()) || thread.is_empty() {
            return Err(anyhow!("not a Gmail thread id"));
        }
        let found = self.raw(&[format!("EXAMINE {}", self.mbox(ALL_MAIL)), format!("UID SEARCH X-GM-THRID {thread}")])?;
        let text = String::from_utf8_lossy(&found);
        let mut uids: Vec<u64> = text
            .lines()
            .filter_map(|l| l.strip_prefix("* SEARCH"))
            .flat_map(|rest| rest.split_whitespace().filter_map(|n| n.parse().ok()).collect::<Vec<_>>())
            .collect();
        uids.sort_unstable();
        let newest: Vec<String> = uids.iter().rev().take(limit).map(|u| u.to_string()).collect();
        if newest.is_empty() {
            return Ok(Vec::new());
        }
        let bytes = self.raw(&[format!(
            "UID FETCH {} (UID FLAGS X-GM-LABELS X-GM-THRID BODY.PEEK[HEADER.FIELDS (FROM TO CC SUBJECT DATE MESSAGE-ID)])",
            newest.join(",")
        )])?;
        let mut list = parse_header_fetch(ALL_MAIL, &bytes);
        list.sort_by_key(|e| e.ts);
        Ok(list)
    }

    /// (UIDNEXT, unread, total) of a mailbox without opening it: cheap
    /// enough to ask every few seconds.
    pub fn status(&mut self, mailbox: &str) -> Result<(u64, u64, u64)> {
        let commands = [format!("STATUS {} (UIDNEXT UNSEEN MESSAGES)", self.mbox(mailbox))];
        let bytes = self.retry_safe(|s| s.raw_once(&commands))?;
        let text = String::from_utf8_lossy(&bytes);
        let line = text.lines().find(|l| l.starts_with("* STATUS")).ok_or_else(|| anyhow!("no STATUS reply"))?;
        let field = |key: &str| -> Option<u64> {
            let at = line.find(&format!("{key} "))? + key.len() + 1;
            line[at..].split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
        };
        Ok((
            field("UIDNEXT").ok_or_else(|| anyhow!("no UIDNEXT"))?,
            field("UNSEEN").unwrap_or(0),
            field("MESSAGES").unwrap_or(0),
        ))
    }

    /// UIDVALIDITY, UIDNEXT and message count, via a read-only EXAMINE.
    pub fn mailbox_status(&mut self, mailbox: &str) -> Result<MailboxStatus> {
        let bytes = self.raw(&[format!("EXAMINE {}", self.mbox(mailbox))])?;
        let text = String::from_utf8_lossy(&bytes);
        let bracket = |key: &str| -> Option<u64> {
            let at = text.find(&format!("[{key} "))? + key.len() + 2;
            text[at..].split(']').next()?.trim().parse().ok()
        };
        let exists = text
            .lines()
            .find_map(|l| l.strip_prefix("* ")?.strip_suffix(" EXISTS")?.trim().parse().ok())
            .unwrap_or(0);
        Ok(MailboxStatus {
            uid_validity: bracket("UIDVALIDITY").ok_or_else(|| anyhow!("no UIDVALIDITY"))?,
            uid_next: bracket("UIDNEXT").ok_or_else(|| anyhow!("no UIDNEXT"))?,
            exists,
        })
    }

    /// (total, unread) for `mailbox`, counted by the server.
    pub fn folder_counts(&mut self, mailbox: &str) -> Result<(u64, u64)> {
        let bytes = self.raw(&[format!("STATUS {} (MESSAGES UNSEEN)", self.mbox(mailbox))])?;
        parse_status_counts(&String::from_utf8_lossy(&bytes)).ok_or_else(|| anyhow!("no STATUS counts for {mailbox}"))
    }

    /// Headers (sender, subject, date, Message-ID, flags) of every message
    /// with a UID in `lo..=hi`. Read-only.
    pub fn headers_in_range(&mut self, mailbox: &str, lo: u64, hi: u64) -> Result<Vec<Envelope>> {
        let list = self.headers_in_range_unstamped(mailbox, lo, hi)?;
        Ok(self.stamp(list))
    }

    fn headers_in_range_unstamped(&mut self, mailbox: &str, lo: u64, hi: u64) -> Result<Vec<Envelope>> {
        self.retry_safe(|s| s.headers_in_range_unstamped_once(mailbox, lo, hi))
    }

    fn headers_in_range_unstamped_once(&mut self, mailbox: &str, lo: u64, hi: u64) -> Result<Vec<Envelope>> {
        let bytes = self.raw(&[
            format!("EXAMINE {}", self.mbox(mailbox)),
            format!("UID FETCH {lo}:{hi} (UID FLAGS X-GM-LABELS X-GM-THRID BODY.PEEK[HEADER.FIELDS (FROM TO CC SUBJECT DATE MESSAGE-ID)])"),
        ])?;
        Ok(parse_header_fetch(mailbox, &bytes))
    }

    /// Raw To/Cc/Subject/Date headers of the newest `n` messages (debugging).
    pub fn recent_headers(&mut self, mailbox: &str, n: u64) -> Result<String> {
        self.retry_safe(|s| s.recent_headers_once(mailbox, n))
    }

    fn recent_headers_once(&mut self, mailbox: &str, n: u64) -> Result<String> {
        let st = self.mailbox_status(mailbox)?;
        let lo = st.uid_next.saturating_sub(n * 20).max(1);
        let bytes = self.raw(&[
            format!("EXAMINE {}", self.mbox(mailbox)),
            format!("UID FETCH {lo}:* (UID BODY.PEEK[HEADER.FIELDS (TO CC SUBJECT DATE)])"),
        ])?;
        Ok(String::from_utf8_lossy(&bytes).to_string())
    }

    /// (name, email, unix time) for every To/Cc recipient of messages with a
    /// UID in `lo..=hi` of `mailbox` (the Sent folder). Read-only.
    pub fn recipients_in_range(&mut self, mailbox: &str, lo: u64, hi: u64) -> Result<Vec<(String, String, i64)>> {
        self.retry_safe(|s| s.recipients_in_range_once(mailbox, lo, hi))
    }

    fn recipients_in_range_once(&mut self, mailbox: &str, lo: u64, hi: u64) -> Result<Vec<(String, String, i64)>> {
        let bytes = self.raw(&[
            format!("EXAMINE {}", self.mbox(mailbox)),
            format!("UID FETCH {lo}:{hi} (UID BODY.PEEK[HEADER.FIELDS (TO CC DATE)])"),
        ])?;
        let mut out = Vec::new();
        for literal in fetch_literals(&bytes) {
            let Some(msg) = mail_parser::MessageParser::default().parse(literal) else { continue };
            let ts = msg.date().map(|d| d.to_timestamp()).unwrap_or(0);
            for list in [msg.to(), msg.cc()].into_iter().flatten() {
                for a in list.iter() {
                    if let Some(email) = a.address() {
                        out.push((a.name().unwrap_or("").to_string(), email.to_string(), ts));
                    }
                }
            }
        }
        Ok(out)
    }

    /// Server-side search with Gmail's own syntax (X-GM-RAW), so it finds
    /// anything the Gmail web search would. Gmail lacks IMAP SORT, which
    /// io-email's search needs, so this speaks IMAP directly: UID SEARCH,
    /// then a header-only UID FETCH for the newest `count` matches.
    pub fn search(&mut self, mailbox: &str, query: &str, count: u32) -> Result<Vec<Envelope>> {
        let list = self.search_unstamped(mailbox, query, count)?;
        Ok(self.stamp(list))
    }

    fn search_unstamped(&mut self, mailbox: &str, query: &str, count: u32) -> Result<Vec<Envelope>> {
        self.retry_safe(|s| s.search_unstamped_once(mailbox, query, count))
    }

    fn search_unstamped_once(&mut self, mailbox: &str, query: &str, count: u32) -> Result<Vec<Envelope>> {
        let query = query.trim();
        // Gmail reads non-ASCII search text only as a UTF-8 literal.
        let search = if query.is_ascii() {
            format!("UID SEARCH X-GM-RAW {}", imap_quote(query))
        } else {
            let q = imap_literal(query).ok_or_else(|| anyhow!("search text can't have a line break"))?;
            format!("UID SEARCH CHARSET UTF-8 X-GM-RAW {q}")
        };
        let responses = self.raw(&[format!("EXAMINE {}", self.mbox(mailbox)), search])?;
        let text = String::from_utf8_lossy(&responses);
        if std::env::var("GPUI_MAIL_DEBUG").is_ok() {
            eprintln!("--- search response ---\n{}", text.chars().take(1500).collect::<String>());
        }
        let mut uids: Vec<u64> = text
            .lines()
            .filter_map(|l| l.strip_prefix("* SEARCH"))
            .flat_map(|rest| rest.split_whitespace().filter_map(|n| n.parse().ok()).collect::<Vec<_>>())
            .collect();
        uids.sort_unstable();
        let newest: Vec<String> = uids.iter().rev().take(count as usize).map(|u| u.to_string()).collect();
        if newest.is_empty() {
            return Ok(Vec::new());
        }
        let fetched = self.raw(&[format!(
            "UID FETCH {} (UID FLAGS X-GM-LABELS X-GM-THRID BODY.PEEK[HEADER.FIELDS (FROM TO CC SUBJECT DATE MESSAGE-ID)])",
            newest.join(",")
        )])?;
        if std::env::var("GPUI_MAIL_DEBUG").is_ok() {
            eprintln!("--- fetch response ---\n{}", String::from_utf8_lossy(&fetched).chars().take(1200).collect::<String>());
        }
        let mut list = parse_header_fetch(mailbox, &fetched);
        list.sort_by(|a, b| b.ts.cmp(&a.ts));
        Ok(list)
    }

    /// Send tagged commands on the authenticated connection and return the
    /// raw response bytes once the last one completes.
    fn raw(&mut self, commands: &[String]) -> Result<Vec<u8>> {
        self.retry(|s| s.raw_once(commands))
    }

    fn raw_once(&mut self, commands: &[String]) -> Result<Vec<u8>> {
        use std::io::{Read, Write};
        let Some(chunks) = wire_chunks(commands) else {
            bail!("refused an IMAP command with a line break in it: {}", commands.join(" ").escape_debug());
        };
        self.back_in_step()?;
        let imap = self.client.imap.as_mut().ok_or_else(|| anyhow!("not connected"))?;
        let stream = &mut imap.inner.stream;
        let last = format!("gm{} ", commands.len() - 1);
        let mut out = Vec::new();
        let mut buf = [0u8; 16 * 1024];
        // The connection gives up on a read after 5 s of silence; Gmail can
        // take far longer (deleting a big label), so keep waiting.
        let deadline = std::time::Instant::now() + REPLY_WAIT;
        let mut chunks = chunks.into_iter().peekable();
        while let Some((bytes, tag)) = chunks.next() {
            let first = !self.out_of_step;
            if let Err(e) = stream.write_all(&bytes).and_then(|_| stream.flush()) {
                // Failing to send the first part means nothing ran: safe to
                // log in again and resend.
                return Err(if first { anyhow!("connection dropped before sending ({e})") } else { anyhow!("{SENT_NOTE} ({e})") });
            }
            self.out_of_step = true;
            if chunks.peek().is_none() {
                break;
            }
            // A literal follows: wait for the server's go-ahead ("+ ...").
            let from = out.len();
            loop {
                if let Some(line) = completion_line(&out, &tag) {
                    self.out_of_step = false;
                    return Err(anyhow!("IMAP: {}", line.trim()));
                }
                let fresh = &out[from..];
                if fresh.starts_with(b"+") || fresh.windows(3).any(|w| w == b"\r\n+") {
                    break;
                }
                let n = match stream.read(&mut buf) {
                    Ok(n) => n,
                    Err(e)
                        if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
                            && std::time::Instant::now() < deadline =>
                    {
                        continue
                    }
                    Err(e) => return Err(anyhow!("{SENT_NOTE} ({e})")),
                };
                if n == 0 {
                    return Err(anyhow!("{SENT_NOTE} (connection closed)"));
                }
                out.extend_from_slice(&buf[..n]);
            }
        }
        loop {
            let n = match stream.read(&mut buf) {
                Ok(n) => n,
                Err(e)
                    if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
                        && std::time::Instant::now() < deadline =>
                {
                    continue
                }
                Err(e) => return Err(anyhow!("{SENT_NOTE} ({e})")),
            };
            if n == 0 {
                return Err(anyhow!("{SENT_NOTE} (connection closed)"));
            }
            out.extend_from_slice(&buf[..n]);
            if let Some(line) = completion_line(&out, &last) {
                self.out_of_step = false;
                let status = line[last.len()..].split_whitespace().next().unwrap_or("");
                if status != "OK" {
                    return Err(anyhow!("IMAP: {}", line.trim()));
                }
                // Earlier commands in the batch must have succeeded too.
                for i in 0..commands.len() - 1 {
                    let tag = format!("gm{i} ");
                    if let Some(l) = completion_line(&out, &tag) {
                        if !l[tag.len()..].starts_with("OK") {
                            return Err(anyhow!("IMAP: {}", l.trim()));
                        }
                    }
                }
                return Ok(out);
            }
        }
    }

    /// Set or clear \\Seen on one message. On Gmail this is the read state
    /// of the conversation copy in every label.
    pub fn set_seen(&mut self, mailbox: &str, id: &str, seen: bool) -> Result<()> {
        self.retry_safe(|s| s.set_seen_once(mailbox, id, seen))
    }

    fn set_seen_once(&mut self, mailbox: &str, id: &str, seen: bool) -> Result<()> {
        use io_email::flag::types::{Flag, FlagOp, IanaFlag};
        let op = if seen { FlagOp::Add } else { FlagOp::Remove };
        self.client
            .store_flags(self.names.on_server(mailbox), &[id], &[Flag::from_iana(IanaFlag::Seen)], op)
            .map_err(|e| anyhow!("{e}"))
    }

    /// What a reply or forward needs from one message.
    pub fn original(&mut self, mailbox: &str, id: &str) -> Result<crate::compose::Original> {
        self.retry_safe(|s| s.original_once(mailbox, id))
    }

    fn original_once(&mut self, mailbox: &str, id: &str) -> Result<crate::compose::Original> {
        let raw = self.client.get_message(self.names.on_server(mailbox), id).map_err(|e| anyhow!("{e}"))?;
        parse_original(&raw)
    }

    /// Store a draft in Gmail's Drafts folder; returns its UID there.
    /// APPEND a draft to Drafts and return its UID.
    ///
    /// If the connection drops mid-APPEND, Gmail may have stored it anyway,
    /// and sending it again would leave two copies. So before retrying,
    /// look in Drafts for a message with this Message-ID that arrived since
    /// the APPEND began (UID at or past the UIDNEXT seen before it).
    pub fn save_draft(&mut self, raw: Vec<u8>) -> Result<String> {
        self.back_in_step()?;
        let message_id = mail_parser::MessageParser::default().parse(&raw).and_then(|m| m.message_id().map(str::to_string));
        let before = message_id.as_ref().and_then(|_| self.mailbox_status(DRAFTS).ok()).map(|st| st.uid_next);
        match self.save_draft_once(raw.clone()) {
            Err(e) if is_dropped(&e) || is_interrupted(&e) => {
                let (Some(id), Some(lo)) = (message_id, before) else {
                    // Can't tell whether it landed: retry only if it surely didn't.
                    if !is_dropped(&e) {
                        return Err(e);
                    }
                    self.reconnect()?;
                    return self.save_draft_once(raw);
                };
                self.reconnect()?;
                if let Some(uid) = self.landed_since(DRAFTS, &id, lo)? {
                    return Ok(uid);
                }
                self.save_draft_once(raw)
            }
            other => other,
        }
    }

    /// When Gmail received each message (INTERNALDATE), as Unix seconds,
    /// keyed by UID. Unlike the Date header, the sender can't set this.
    pub fn received_at(&mut self, mailbox: &str, ids: &[String]) -> Result<std::collections::HashMap<String, i64>> {
        self.retry_safe(|s| s.received_at_once(mailbox, ids))
    }

    fn received_at_once(&mut self, mailbox: &str, ids: &[String]) -> Result<std::collections::HashMap<String, i64>> {
        let ids: Vec<&String> = ids.iter().filter(|i| !i.is_empty() && i.bytes().all(|b| b.is_ascii_digit())).collect();
        if ids.is_empty() {
            return Ok(Default::default());
        }
        let set = ids.iter().map(|i| i.as_str()).collect::<Vec<_>>().join(",");
        let bytes = self.raw(&[format!("EXAMINE {}", self.mbox(mailbox)), format!("UID FETCH {set} (UID INTERNALDATE)")])?;
        Ok(parse_internaldates(&String::from_utf8_lossy(&bytes)))
    }

    /// The newest UID at or past `lo` in `mailbox` whose Message-ID is `id`.
    fn landed_since(&mut self, mailbox: &str, id: &str, lo: u64) -> Result<Option<String>> {
        let id = id.trim().trim_start_matches('<').trim_end_matches('>');
        if !findable_message_id(id) {
            return Ok(None);
        }
        let found = self.raw(&[
            format!("EXAMINE {}", self.mbox(mailbox)),
            format!("UID SEARCH UID {lo}:* HEADER Message-ID {}", imap_quote(id)),
        ])?;
        Ok(String::from_utf8_lossy(&found)
            .lines()
            .filter_map(|l| l.strip_prefix("* SEARCH"))
            .flat_map(|rest| rest.split_whitespace().filter_map(|n| n.parse::<u64>().ok()).collect::<Vec<_>>())
            // "lo:*" also matches the highest UID when none is at or past lo.
            .filter(|u| *u >= lo)
            .max()
            .map(|u| u.to_string()))
    }

    fn save_draft_once(&mut self, raw: Vec<u8>) -> Result<String> {
        use io_email::flag::types::{Flag, IanaFlag};
        self.client
            .add_message(self.names.on_server(DRAFTS), &[Flag::from_iana(IanaFlag::Draft), Flag::from_iana(IanaFlag::Seen)], raw)
            .map_err(|e| anyhow!("{e}"))
    }

    /// UID MOVE in batches. On Gmail, moving to All Mail is "archive"
    /// (drops the Inbox/label) and moving to Trash is "delete".
    pub fn move_ids(&mut self, from: &str, to: &str, ids: &[String]) -> Result<()> {
        self.retry(|s| s.move_ids_once(from, to, ids))
    }

    /// UID MOVE in batches, on our own command path: it waits as long as
    /// Gmail needs (moving hundreds takes more than the 5 s the library's
    /// own move allows). Moving UIDs that already left is a no-op.
    fn move_ids_once(&mut self, from: &str, to: &str, ids: &[String]) -> Result<()> {
        for chunk in ids.chunks(MOVE_BATCH) {
            self.raw(&[format!("SELECT {}", self.mbox(from)), format!("UID MOVE {} {}", chunk.join(","), self.mbox(to))])?;
        }
        Ok(())
    }

    /// UID of the message with `message_id` in `mailbox`, if it's there.
    pub fn find_by_message_id(&mut self, mailbox: &str, message_id: &str) -> Result<Option<String>> {
        let bytes = self.raw(&[
            format!("EXAMINE {}", self.mbox(mailbox)),
            format!("UID SEARCH HEADER Message-ID {}", imap_quote(message_id)),
        ])?;
        let text = String::from_utf8_lossy(&bytes);
        Ok(text
            .lines()
            .filter_map(|l| l.strip_prefix("* SEARCH"))
            .flat_map(|r| r.split_whitespace().map(str::to_string).collect::<Vec<_>>())
            .last())
    }

    /// `UID STORE <ids> <op>` in `mailbox`, e.g. `+FLAGS.SILENT (\Flagged)`
    /// or `-X-GM-LABELS.SILENT (\Important)`. Gmail labels are per message,
    /// so this works from whichever folder the copy is listed in.
    pub fn store_op(&mut self, mailbox: &str, ids: &[String], op: &str) -> Result<()> {
        for chunk in ids.chunks(500) {
            self.raw(&[
                format!("SELECT {}", self.mbox(mailbox)),
                format!("UID STORE {} {op}", chunk.join(",")),
            ])?;
        }
        Ok(())
    }

    /// UID COPY in batches. On Gmail, copying into a label folder adds the
    /// label (the message isn't duplicated).
    pub fn copy_ids(&mut self, from: &str, to: &str, ids: &[String]) -> Result<()> {
        self.retry(|s| s.copy_ids_once(from, to, ids))
    }

    fn copy_ids_once(&mut self, from: &str, to: &str, ids: &[String]) -> Result<()> {
        for chunk in ids.chunks(MOVE_BATCH) {
            self.raw(&[format!("SELECT {}", self.mbox(from)), format!("UID COPY {} {}", chunk.join(","), self.mbox(to))])?;
        }
        Ok(())
    }

    /// Gmail labels on messages in `mailbox`: uid → labels (Gmail's own
    /// ones like \\Inbox left out).
    pub fn labels_of(&mut self, mailbox: &str, ids: &[String]) -> Result<std::collections::HashMap<String, Vec<String>>> {
        let mut out = std::collections::HashMap::new();
        if ids.is_empty() {
            return Ok(out);
        }
        let bytes = self.raw(&[
            format!("EXAMINE {}", self.mbox(mailbox)),
            format!("UID FETCH {} (UID X-GM-LABELS)", ids.join(",")),
        ])?;
        for line in String::from_utf8_lossy(&bytes).lines().filter(|l| l.starts_with("* ")) {
            let Some(at) = line.find("UID ") else { continue };
            let uid: String = line[at + 4..].chars().take_while(|c| c.is_ascii_digit()).collect();
            out.insert(uid, parse_gm_labels(line).into_iter().filter(|l| !l.starts_with('\\')).collect());
        }
        Ok(out)
    }

    /// Whether a label exists right now (asks the server).
    fn has_label(&mut self, name: &str) -> Result<bool> {
        Ok(self.mailboxes()?.iter().any(|m| m == name))
    }

    /// These settle on the result rather than the reply: if the command
    /// failed or the connection broke, the label list says whether the
    /// change happened (perhaps from an earlier try).
    pub fn create_label(&mut self, name: &str) -> Result<()> {
        match self.raw(&[format!("CREATE {}", self.mbox(name))]) {
            Ok(_) => Ok(()),
            Err(e) => if self.has_label(name).unwrap_or(false) { Ok(()) } else { Err(e) },
        }
    }

    /// On Gmail renaming a label renames the labels nested under it too.
    pub fn rename_label(&mut self, from: &str, to: &str) -> Result<()> {
        match self.raw(&[format!("RENAME {} {}", self.mbox(from), self.mbox(to))]) {
            Ok(_) => Ok(()),
            Err(e) => {
                let done = self.has_label(to).unwrap_or(false) && !self.has_label(from).unwrap_or(true);
                if done { Ok(()) } else { Err(e) }
            }
        }
    }

    /// On Gmail this removes the label; the messages stay in All Mail.
    pub fn delete_label(&mut self, name: &str) -> Result<()> {
        match self.raw(&[format!("DELETE {}", self.mbox(name))]) {
            Ok(_) => Ok(()),
            Err(e) => if self.has_label(name).unwrap_or(true) { Err(e) } else { Ok(()) },
        }
    }

    /// Add (or remove) a Gmail label on messages in `mailbox`.
    pub fn set_label(&mut self, mailbox: &str, ids: &[String], label: &str, on: bool) -> Result<()> {
        let op = format!("{}X-GM-LABELS ({})", if on { "+" } else { "-" }, self.mbox(label));
        self.store_op(mailbox, ids, &op)
    }

    /// Delete messages forever. Only in Trash or Spam: anywhere else on
    /// Gmail it would just remove a label, and it's never what's meant.
    pub fn purge(&mut self, mailbox: &str, ids: &[String]) -> Result<()> {
        ensure_trash_or_spam(mailbox)?;
        for chunk in ids.chunks(500) {
            let set = chunk.join(",");
            self.raw(&[
                format!("SELECT {}", self.mbox(mailbox)),
                format!("UID STORE {set} +FLAGS.SILENT (\\Deleted)"),
                format!("UID EXPUNGE {set}"),
            ])?;
        }
        Ok(())
    }

    /// Empty Trash or Spam on the server (everything, not just what's
    /// loaded). Returns how many messages were deleted.
    pub fn empty_folder(&mut self, mailbox: &str) -> Result<u64> {
        ensure_trash_or_spam(mailbox)?;
        let n = self.mailbox_status(mailbox)?.exists;
        if n > 0 {
            self.raw(&[
                format!("SELECT {}", self.mbox(mailbox)),
                "STORE 1:* +FLAGS.SILENT (\\Deleted)".to_string(),
                "EXPUNGE".to_string(),
            ])?;
        }
        Ok(n)
    }

    /// Every UID in a mailbox (read-only).
    pub fn all_uids(&mut self, mailbox: &str) -> Result<Vec<String>> {
        let bytes = self.raw(&[format!("EXAMINE {}", self.mbox(mailbox)), "UID SEARCH ALL".to_string()])?;
        let text = String::from_utf8_lossy(&bytes);
        Ok(text
            .lines()
            .filter_map(|l| l.strip_prefix("* SEARCH"))
            .flat_map(|rest| rest.split_whitespace().map(str::to_string).collect::<Vec<_>>())
            .collect())
    }

    /// Move everything in `mailbox` to Trash, in batches. Returns how many.
    pub fn trash_all(&mut self, mailbox: &str) -> Result<usize> {
        if is_trash_or_spam(mailbox) || mailbox.eq_ignore_ascii_case(INBOX) || mailbox.starts_with("[Gmail]/") {
            return Err(anyhow!("Not moving all of {mailbox} to Trash"));
        }
        // Gmail sometimes answers a bulk MOVE with "NO System Error" part way
        // through. Each round re-reads what's still here and carries on, so a
        // hiccup costs a pause rather than the whole job.
        let mut moved = 0;
        let mut failures = 0;
        loop {
            let uids = self.all_uids(mailbox)?;
            if uids.is_empty() {
                return Ok(moved);
            }
            let mut progressed = false;
            let mut last_err = None;
            for chunk in uids.chunks(MOVE_BATCH) {
                match self.move_ids(mailbox, TRASH, chunk) {
                    Ok(()) => {
                        moved += chunk.len();
                        progressed = true;
                    }
                    Err(e) => {
                        last_err = Some(e);
                        break;
                    }
                }
            }
            match last_err {
                None => continue,
                Some(e) => {
                    failures = if progressed { 1 } else { failures + 1 };
                    if failures >= 4 {
                        return Err(e.context(format!("moved {moved}, then Gmail kept refusing")));
                    }
                    std::thread::sleep(std::time::Duration::from_secs(3 * failures as u64));
                }
            }
        }
    }

    /// Create a label if it doesn't exist yet.
    pub fn ensure_mailbox(&mut self, name: &str) -> Result<()> {
        self.retry(|s| s.ensure_mailbox_once(name))
    }

    fn ensure_mailbox_once(&mut self, name: &str) -> Result<()> {
        let exists = self.mailboxes()?.iter().any(|m| m.eq_ignore_ascii_case(name));
        if !exists {
            self.client.create_mailbox(self.names.on_server(name)).map_err(|e| anyhow!("{e}"))?;
        }
        Ok(())
    }

    /// UIDs in `mailbox` of messages from `email` (read-only search).
    pub fn uids_from(&mut self, mailbox: &str, email: &str) -> Result<Vec<String>> {
        let bytes = self.raw(&[
            format!("EXAMINE {}", self.mbox(mailbox)),
            format!("UID SEARCH FROM {}", imap_quote(email)),
        ])?;
        let text = String::from_utf8_lossy(&bytes);
        let hits: Vec<String> = text
            .lines()
            .filter_map(|l| l.strip_prefix("* SEARCH"))
            .flat_map(|r| r.split_whitespace().map(str::to_string).collect::<Vec<_>>())
            .collect();
        let mut out = Vec::new();
        for chunk in hits.chunks(MOVE_BATCH) {
            let bytes = self.raw(&[
                format!("EXAMINE {}", self.mbox(mailbox)),
                format!("UID FETCH {} (UID BODY.PEEK[HEADER.FIELDS (FROM)])", chunk.join(",")),
            ])?;
            out.extend(sent_by(&parse_header_fetch(mailbox, &bytes), email));
        }
        Ok(out)
    }

    pub fn delete_mailbox(&mut self, name: &str) -> Result<()> {
        self.retry(|s| s.delete_mailbox_once(name))
    }

    fn delete_mailbox_once(&mut self, name: &str) -> Result<()> {
        self.client.delete_mailbox(self.names.on_server(name)).map_err(|e| anyhow!("{e}"))
    }

    pub fn delete_message(&mut self, mailbox: &str, id: &str) -> Result<()> {
        self.retry(|s| s.delete_message_once(mailbox, id))
    }

    fn delete_message_once(&mut self, mailbox: &str, id: &str) -> Result<()> {
        self.client.delete_message(self.names.on_server(mailbox), id).map_err(|e| anyhow!("{e}"))
    }

    /// Body of one message: readable text (always) and the original HTML
    /// part when the message has one.
    pub fn body(&mut self, mailbox: &str, id: &str) -> Result<(String, Option<String>, Vec<crate::model::Attachment>)> {
        self.retry_safe(|s| s.body_once(mailbox, id))
    }

    fn body_once(&mut self, mailbox: &str, id: &str) -> Result<(String, Option<String>, Vec<crate::model::Attachment>)> {
        let raw = self.client.get_message(self.names.on_server(mailbox), id).map_err(|e| anyhow!("{e}"))?;
        let msg = mail_parser::MessageParser::default()
            .parse(&raw)
            .ok_or_else(|| anyhow!("Could not parse message"))?;
        // mail-parser converts between text and HTML on demand; only keep
        // HTML when the message really has an HTML part.
        let html = msg
            .html_part(0)
            .filter(|p| p.is_text_html())
            .and_then(|_| msg.body_html(0))
            .map(|h| h.into_owned());
        let has_text_part = msg.text_part(0).map(|p| !p.is_text_html()).unwrap_or(false);
        let text = match (&html, has_text_part) {
            (_, true) => msg.body_text(0).map(|t| t.trim().to_string()).unwrap_or_default(),
            (Some(h), false) => html_to_text(h),
            (None, false) => "(no text body)".to_string(),
        };
        let files = attachment_parts(&msg, html.as_deref())
            .into_iter()
            .map(|(name, mime, part)| crate::model::Attachment { name, mime, size: part.contents().len() as u64 })
            .collect();
        let html = with_images(&msg, html, &text);
        Ok((text, html, files))
    }

    pub fn content(&mut self, mailbox: &str, id: &str) -> Result<Content> {
        self.retry_safe(|s| s.content_once(mailbox, id))
    }

    fn content_once(&mut self, mailbox: &str, id: &str) -> Result<Content> {
        let raw = self.client.get_message(self.names.on_server(mailbox), id).map_err(|e| anyhow!("{e}"))?;
        Ok(parse_content(&raw))
    }

    /// The bytes of attachment `index` (as listed by `body`).
    pub fn attachment(&mut self, mailbox: &str, id: &str, index: usize) -> Result<(String, Vec<u8>)> {
        self.retry_safe(|s| s.attachment_once(mailbox, id, index))
    }

    fn attachment_once(&mut self, mailbox: &str, id: &str, index: usize) -> Result<(String, Vec<u8>)> {
        let raw = self.client.get_message(self.names.on_server(mailbox), id).map_err(|e| anyhow!("{e}"))?;
        let msg = mail_parser::MessageParser::default()
            .parse(&raw)
            .ok_or_else(|| anyhow!("Could not parse message"))?;
        let html = msg.html_part(0).filter(|p| p.is_text_html()).and_then(|_| msg.body_html(0)).map(|h| h.into_owned());
        let parts = attachment_parts(&msg, html.as_deref());
        let (name, _, part) = parts.into_iter().nth(index).ok_or_else(|| anyhow!("That attachment is gone"))?;
        Ok((name, part.contents().to_vec()))
    }
}

/// Send one message through Gmail's SMTP server (it files the copy in
/// Sent Mail itself) to exactly `recipients`, which may include addresses
/// not in the headers (Bcc). A fresh connection per send.
pub fn send_raw(account: &str, raw: Vec<u8>, recipients: &[String]) -> Result<()> {
    use io_smtp::rfc5321::types::{
        domain::Domain, ehlo_domain::EhloDomain, forward_path::ForwardPath, local_part::LocalPart, mailbox::Mailbox,
        reverse_path::ReversePath,
    };
    use std::borrow::Cow;
    let mailbox = |addr: &str| -> Result<Mailbox<'static>> {
        let (local, domain) = addr.rsplit_once('@').filter(|(l, d)| !l.is_empty() && !d.is_empty()).ok_or_else(|| anyhow!("Not an address: {addr}"))?;
        Ok(Mailbox {
            local_part: LocalPart(Cow::Owned(local.to_string())),
            domain: EhloDomain::Domain(Domain(Cow::Owned(domain.to_string()))),
        })
    };
    if recipients.is_empty() {
        return Err(anyhow!("No recipients"));
    }
    let forwards = recipients.iter().map(|r| mailbox(r).map(ForwardPath::from)).collect::<Result<Vec<_>>>()?;
    let reverse = ReversePath::Mailbox(mailbox(account)?);
    let url = Url::parse(crate::accounts::smtp_url(account))?;
    let sasl = crate::accounts::sasl(account)?;
    let ehlo = io_smtp::rfc5321::types::ehlo_domain::EhloDomain::from(std::net::Ipv4Addr::LOCALHOST);
    let mut client = EmailClientStd::new()
        .connect_smtp(&url, &Tls::default(), false, ehlo, Some(sasl))
        .map_err(|e| anyhow!("SMTP login failed: {e}"))?;
    let smtp = client.smtp.as_mut().ok_or_else(|| anyhow!("SMTP not connected"))?;
    smtp.inner.send(reverse, forwards, raw).map_err(|e| anyhow!("Send failed: {e}"))
}

/// Log in to the SMTP server and disconnect without sending anything.
pub fn smtp_check(account: &str) -> Result<()> {
    let url = Url::parse(crate::accounts::smtp_url(account))?;
    let sasl = crate::accounts::sasl(account)?;
    let ehlo = io_smtp::rfc5321::types::ehlo_domain::EhloDomain::from(std::net::Ipv4Addr::LOCALHOST);
    EmailClientStd::new()
        .connect_smtp(&url, &Tls::default(), false, ehlo, Some(sasl))
        .map(|_| ())
        .map_err(|e| anyhow!("SMTP login failed: {e}"))
}

/// Largest image embedded into the page (bigger ones are skipped).
const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;

/// Embed the message's own images as data: URIs, so they display without
/// any network access (the view's CSP allows data: images only):
/// - images referenced from the HTML as `cid:` are swapped in place;
/// - other images (photos sent as attachments) go in a gallery at the end.
/// Text-only messages with images get a small HTML page built around the
/// text so the gallery can show.
/// The files a person would call attachments: every attached part except
/// images the HTML shows in place (logos, inline pictures). In order, with
/// a name and a type.
pub fn attachment_parts<'a>(
    msg: &'a mail_parser::Message<'a>,
    html: Option<&str>,
) -> Vec<(String, String, &'a mail_parser::MessagePart<'a>)> {
    use mail_parser::MimeHeaders as _;
    let mut out = Vec::new();
    for (n, part) in msg.attachments().enumerate() {
        let ct = part.content_type();
        let mime = ct
            .map(|c| format!("{}/{}", c.c_type, c.c_subtype.as_deref().unwrap_or("octet-stream")).to_ascii_lowercase())
            .unwrap_or_else(|| "application/octet-stream".into());
        let cid = part.content_id().map(|c| c.trim().trim_matches(|c| c == '<' || c == '>').to_string());
        let shown_inline = match (html, &cid) {
            (Some(h), Some(c)) if !c.is_empty() => h.contains(&format!("cid:{c}")),
            _ => false,
        };
        if shown_inline || part.contents().is_empty() {
            continue;
        }
        let name = part.attachment_name().map(str::to_string).unwrap_or_else(|| {
            if mime == "message/rfc822" {
                "Forwarded message.eml".to_string()
            } else {
                let ext = mime.rsplit('/').next().unwrap_or("bin");
                format!("attachment-{}.{ext}", n + 1)
            }
        });
        out.push((name, mime, part));
    }
    out
}

fn with_images(msg: &mail_parser::Message, html: Option<String>, text: &str) -> Option<String> {
    use base64::Engine as _;
    use mail_parser::MimeHeaders as _;
    let mut html = html;
    let mut gallery: Vec<(String, String)> = Vec::new();
    for part in &msg.parts {
        let Some(ct) = part.content_type() else { continue };
        if !ct.c_type.eq_ignore_ascii_case("image") {
            continue;
        }
        let bytes = part.contents();
        if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
            continue;
        }
        let subtype = ct.c_subtype.as_deref().unwrap_or("png").to_ascii_lowercase();
        let uri = format!(
            "data:image/{subtype};base64,{}",
            base64::engine::general_purpose::STANDARD.encode(bytes)
        );
        let cid = part.content_id().map(|c| c.trim().trim_matches(|c| c == '<' || c == '>').to_string());
        let placed = match (&mut html, cid) {
            (Some(h), Some(cid)) if !cid.is_empty() => {
                let needle = format!("cid:{cid}");
                let found = h.contains(&needle);
                if found {
                    *h = h.replace(&needle, &uri);
                }
                found
            }
            _ => false,
        };
        if !placed {
            let name = part.attachment_name().unwrap_or("image").to_string();
            gallery.push((name, uri));
        }
    }
    if gallery.is_empty() {
        return html;
    }
    let mut figures = String::from(
        "<div style=\"margin-top:24px;border-top:1px solid #ddd;padding-top:12px;\
         font:12px -apple-system,Helvetica,sans-serif;color:#666\">",
    );
    for (name, uri) in &gallery {
        figures.push_str(&format!(
            "<figure style=\"margin:0 0 16px\"><img src=\"{uri}\" style=\"max-width:100%;border-radius:6px\">\
             <figcaption>{}</figcaption></figure>",
            escape_html(name)
        ));
    }
    figures.push_str("</div>");
    Some(match html {
        Some(mut h) => match h.to_ascii_lowercase().rfind("</body>") {
            Some(at) => {
                h.insert_str(at, &figures);
                h
            }
            None => h + &figures,
        },
        None => format!(
            "<div style=\"white-space:pre-wrap;font:14px -apple-system,Helvetica,sans-serif\">{}</div>{figures}",
            escape_html(text)
        ),
    })
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// IMAP quoted string.
/// The number after `X-GM-THRID` in a FETCH reply.
pub fn thread_id(line: &str) -> Option<String> {
    let at = line.find("X-GM-THRID ")? + "X-GM-THRID ".len();
    let id: String = line[at..].chars().take_while(|c| c.is_ascii_digit()).collect();
    (!id.is_empty()).then_some(id)
}

/// The list in `X-GM-LABELS (...)`: quoted strings and bare atoms.
pub fn parse_gm_labels(line: &str) -> Vec<String> {
    let Some(at) = line.find("X-GM-LABELS (") else { return Vec::new() };
    let mut out = Vec::new();
    let mut chars = line[at + "X-GM-LABELS (".len()..].chars().peekable();
    loop {
        while chars.peek() == Some(&' ') {
            chars.next();
        }
        match chars.peek() {
            None | Some(')') => break,
            Some('"') => {
                chars.next();
                let mut s = String::new();
                while let Some(c) = chars.next() {
                    match c {
                        '\\' => {
                            if let Some(n) = chars.next() {
                                s.push(n)
                            }
                        }
                        '"' => break,
                        c => s.push(c),
                    }
                }
                out.push(crate::folders::decode(&s));
            }
            _ => {
                let mut s = String::new();
                while let Some(&c) = chars.peek() {
                    if c == ' ' || c == ')' {
                        break;
                    }
                    s.push(c);
                    chars.next();
                }
                out.push(crate::folders::decode(&s));
            }
        }
    }
    out
}

/// Messages per MOVE/COPY command.
const MOVE_BATCH: usize = 200;

/// How long to wait for the server to answer a command.
const REPLY_WAIT: std::time::Duration = std::time::Duration::from_secs(120);

/// The connection broke after a command went out: it may have run, so it is
/// never sent again automatically.
const SENT_NOTE: &str = "the connection broke while Gmail was working on it; it may have gone through";

/// Errors that mean the connection was already gone when we tried to use it
/// (so nothing ran and it's safe to log in again and repeat), rather than
/// that the server said no or went quiet mid-command.
pub fn is_dropped(e: &anyhow::Error) -> bool {
    let text = format!("{e:#}").to_lowercase();
    if text.contains("may have gone through") {
        return false;
    }
    ["broken pipe", "os error 32", "connection reset", "os error 54", "not connected", "dropped before sending", "* bye"]
        .iter()
        .any(|k| text.contains(k))
}

pub fn is_interrupted(e: &anyhow::Error) -> bool {
    let text = format!("{e:#}").to_lowercase();
    ["may have gone through", "os error 35", "temporarily unavailable", "timed out", "close_notify", "unexpected eof", "connection closed"]
        .iter()
        .any(|k| text.contains(k))
}

/// The only folders permanent deletion is allowed in.
pub fn is_trash_or_spam(mailbox: &str) -> bool {
    mailbox.eq_ignore_ascii_case(TRASH) || mailbox.eq_ignore_ascii_case(SPAM)
}

fn ensure_trash_or_spam(mailbox: &str) -> Result<()> {
    if is_trash_or_spam(mailbox) {
        Ok(())
    } else {
        Err(anyhow!("Refusing to delete forever outside Trash and Spam ({mailbox})"))
    }
}

/// Whether a Message-ID can be searched for safely: not empty, and nothing
/// that would break out of the quoted search term.
pub fn findable_message_id(message_id: &str) -> bool {
    let id = message_id.trim().trim_start_matches('<').trim_end_matches('>');
    !id.is_empty() && !id.contains(['"', '\\', '\r', '\n'])
}

/// No CR, LF or NUL: text from a message or a plugin can't end our IMAP
/// command early and start one of its own.
fn one_line(command: &str) -> bool {
    !command.contains(['\r', '\n', '\0'])
}

/// A string argument that may hold any UTF-8 text, as an IMAP literal
/// (`{n}` CRLF, then the bytes). Plain quoted strings must be 7-bit ASCII,
/// so Gmail mangles "café" sent that way. `raw` sends the bytes once the
/// server says to go ahead. `None` for text with a line break or NUL.
pub fn imap_literal(s: &str) -> Option<String> {
    one_line(s).then(|| format!("{{{}}}\r\n{s}", s.len()))
}

/// The bytes `raw` writes for `commands`, split where it must wait for the
/// server's go-ahead before a literal, each with its command's tag. `None`
/// if a command has a line break outside a literal, or a literal holds one,
/// so text can't smuggle in a second command.
fn wire_chunks(commands: &[String]) -> Option<Vec<(Vec<u8>, String)>> {
    let mut chunks = Vec::new();
    let mut current = Vec::new();
    for (i, c) in commands.iter().enumerate() {
        let tag = format!("gm{i} ");
        current.extend_from_slice(tag.as_bytes());
        let bytes = c.as_bytes();
        let mut quoted = false;
        let mut at = 0;
        while at < bytes.len() {
            let b = bytes[at];
            match b {
                b'\\' if quoted => {
                    current.extend_from_slice(bytes.get(at..at + 2)?);
                    at += 2;
                    continue;
                }
                b'"' => quoted = !quoted,
                // Only a literal written by `imap_literal`, outside any
                // quoted string, may carry a line break.
                b'{' if !quoted => {
                    if let Some(close) = c[at..].find("}\r\n").map(|n| at + n) {
                        if let Ok(len) = c[at + 1..close].parse::<usize>() {
                            current.extend_from_slice(&bytes[at..close + 3]);
                            chunks.push((std::mem::take(&mut current), tag.clone()));
                            let body = c.get(close + 3..close + 3 + len)?;
                            if !one_line(body) {
                                return None;
                            }
                            current.extend_from_slice(body.as_bytes());
                            at = close + 3 + len;
                            continue;
                        }
                    }
                }
                b'\r' | b'\n' | 0 => return None,
                _ => {}
            }
            current.push(b);
            at += 1;
        }
        current.extend_from_slice(b"\r\n");
    }
    chunks.push((current, format!("gm{} ", commands.len().saturating_sub(1))));
    Some(chunks)
}

/// A folder or label name as a quoted IMAP argument, in modified UTF-7.
/// Gmail's own folders need `Session::mbox`, which knows their local names.
pub fn imap_mailbox(name: &str) -> String {
    imap_quote(&crate::folders::encode(name))
}

pub fn imap_quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// UID → INTERNALDATE (Unix seconds) from `* n FETCH (UID u INTERNALDATE
/// "24-Nov-2026 21:13:00 +0000")` lines, in either order.
fn parse_internaldates(text: &str) -> std::collections::HashMap<String, i64> {
    let mut out = std::collections::HashMap::new();
    for line in text.lines().filter(|l| l.starts_with("* ") && l.contains(" FETCH (")) {
        let uid = line.split("UID ").nth(1).and_then(|r| r.split(|c: char| !c.is_ascii_digit()).next()).filter(|u| !u.is_empty());
        let date = line.split("INTERNALDATE \"").nth(1).and_then(|r| r.split('"').next());
        let ts = date.and_then(|d| chrono::DateTime::parse_from_str(d.trim(), "%d-%b-%Y %H:%M:%S %z").ok()).map(|d| d.timestamp());
        if let (Some(uid), Some(ts)) = (uid, ts) {
            out.insert(uid.to_string(), ts);
        }
    }
    out
}

/// The tagged completion line for `tag` ("gm1 OK ..."), if received.
fn completion_line(bytes: &[u8], tag: &str) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    text.split("\r\n")
        .find(|l| l.starts_with(tag))
        .filter(|_| text.ends_with("\r\n"))
        .map(str::to_string)
}

/// Parse "* n FETCH (UID u FLAGS (...) BODY[HEADER.FIELDS (...)] {len}\r\n<headers>)"
/// responses into envelopes.
fn parse_header_fetch(mailbox: &str, bytes: &[u8]) -> Vec<Envelope> {
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some(start) = find(bytes, b"* ", pos) {
        let Some(fetch) = find(bytes, b" FETCH (", start) else { break };
        // Only treat it as ours if FETCH is on the same line.
        if bytes[start..fetch].contains(&b'\n') {
            pos = start + 2;
            continue;
        }
        let Some(open) = find(bytes, b"{", fetch) else { break };
        let Some(close) = find(bytes, b"}\r\n", open) else { break };
        let len: usize = String::from_utf8_lossy(&bytes[open + 1..close]).parse().unwrap_or(0);
        let lit_start = close + 3;
        let lit_end = (lit_start + len).min(bytes.len());
        let tail_end = find(bytes, b"\r\n", lit_end).unwrap_or(bytes.len());
        let meta = format!(
            "{} {}",
            String::from_utf8_lossy(&bytes[fetch..open]),
            String::from_utf8_lossy(&bytes[lit_end..tail_end])
        );
        pos = tail_end;
        let uid = meta
            .split_whitespace()
            .skip_while(|w| w.trim_start_matches('(') != "UID")
            .nth(1)
            .map(|u| u.trim_matches(|c: char| !c.is_ascii_digit()).to_string());
        let Some(uid) = uid.filter(|u| !u.is_empty()) else { continue };
        let flags = meta.find("FLAGS (").map(|i| meta[i..].split(')').next().unwrap_or("").to_string()).unwrap_or_default();
        let unread = meta.contains("FLAGS (") && !flags.contains("\\Seen");
        let starred = flags.contains("\\Flagged");
        let important = meta.contains("\\Important") || mailbox.eq_ignore_ascii_case(IMPORTANT);
        let Some(msg) = mail_parser::MessageParser::default().parse(&bytes[lit_start..lit_end]) else {
            continue;
        };
        let sender = msg.from().and_then(|a| a.first());
        let from_email = sender.and_then(|a| a.address()).unwrap_or_default().to_string();
        let from = sender
            .and_then(|a| a.name())
            .filter(|n| !n.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| if from_email.is_empty() { "(unknown sender)".into() } else { from_email.clone() });
        let subject = msg.subject().filter(|s| !s.trim().is_empty()).unwrap_or("(no subject)").to_string();
        let ts = msg.date().map(|d| d.to_timestamp()).unwrap_or(0);
        let mut to = Vec::new();
        for list in [msg.to(), msg.cc()].into_iter().flatten() {
            for a in list.iter() {
                if let Some(email) = a.address() {
                    to.push((a.name().unwrap_or("").trim().to_string(), email.to_string()));
                }
            }
        }
        out.push(Envelope {
            mailbox: mailbox.to_string(),
            id: uid,
            message_id: msg.message_id().map(str::to_string),
            from: from.into(),
            from_email: from_email.into(),
            subject: subject.into(),
            ts,
            date: crate::model::display_date(ts),
            preview: "".into(),
            body: None,
            html: None,
            unread,
            starred,
            important,
            attachments: Vec::new(),
            account: Default::default(),
            to,
            thread: thread_id(&meta),
            labels: parse_gm_labels(&meta),
        });
    }
    out
}

/// IDs of the messages whose From address is exactly `email`. Gmail's
/// FROM search also matches display names and parts of addresses, so its
/// results are checked against the headers.
fn sent_by(list: &[Envelope], email: &str) -> Vec<String> {
    list.iter().filter(|e| e.from_email.trim().eq_ignore_ascii_case(email.trim())).map(|e| e.id.clone()).collect()
}

/// What a reply, forward or reopened draft needs from one raw message.
pub fn parse_original(raw: &[u8]) -> Result<crate::compose::Original> {
    use mail_parser::{Address, HeaderValue};
    let msg = mail_parser::MessageParser::default()
        .parse(&raw)
        .ok_or_else(|| anyhow!("Could not parse message"))?;
    let list = |a: Option<&Address>| -> Vec<(String, String)> {
        a.map(|a| {
            a.iter()
                .filter_map(|x| {
                    let email = x.address()?.to_string();
                    Some((x.name().unwrap_or("").to_string(), email))
                })
                .collect()
        })
        .unwrap_or_default()
    };
    let references = match msg.references() {
        HeaderValue::Text(t) => vec![t.to_string()],
        HeaderValue::TextList(v) => v.iter().map(|t| t.to_string()).collect(),
        _ => Vec::new(),
    };
    let date = msg
        .date()
        .and_then(|d| chrono::DateTime::from_timestamp(d.to_timestamp(), 0))
        .map(|d| d.with_timezone(&chrono::Local).format("%a, %b %-d, %Y at %-I:%M %p").to_string())
        .unwrap_or_default();
    let text = match msg.body_text(0) {
        Some(t) if !msg.text_part(0).map(|p| p.is_text_html()).unwrap_or(true) => t.trim().to_string(),
        _ => msg.body_html(0).map(|h| html_to_text(&h)).unwrap_or_default(),
    };
    let quoted = match msg.html_part(0).filter(|p| p.is_text_html()).and_then(|_| msg.body_html(0)) {
        Some(h) => readable_text(&html_for_quote(&h)),
        None => readable_text(&text),
    };
    Ok(crate::compose::Original {
        from: list(msg.from()),
        reply_to: list(msg.reply_to()),
        to: list(msg.to()),
        cc: list(msg.cc()),
        bcc: list(msg.bcc()),
        message_id: msg.message_id().map(str::to_string),
        references,
        subject: msg.subject().unwrap_or("").to_string(),
        in_reply_to: match msg.in_reply_to() {
            HeaderValue::Text(t) => Some(t.to_string()),
            HeaderValue::TextList(v) => v.first().map(|t| t.to_string()),
            _ => None,
        },
        mono: msg.header_raw("X-Wax-Mono").map(|v| v.trim() == "1"),
        signature: msg.header_raw("X-Wax-Signature").map(|v| v.trim().parse().ok()),
        date,
        quoted,
        files: {
            let html = msg.html_part(0).filter(|p| p.is_text_html()).and_then(|_| msg.body_html(0)).map(|h| h.into_owned());
            attachment_parts(&msg, html.as_deref())
                .into_iter()
                .map(|(name, _, part)| (name, part.contents().to_vec()))
                .collect()
        },
        text,
    })
}

/// The literal payloads ({n}\r\n...) of a FETCH response, in order.
fn fetch_literals(bytes: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some(open) = find(bytes, b"{", pos) {
        let Some(close) = find(bytes, b"}\r\n", open) else { break };
        let Ok(len) = String::from_utf8_lossy(&bytes[open + 1..close]).parse::<usize>() else {
            pos = open + 1;
            continue;
        };
        let start = close + 3;
        let end = (start + len).min(bytes.len());
        out.push(&bytes[start..end]);
        pos = end;
    }
    out
}

fn find(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if from >= hay.len() {
        return None;
    }
    hay[from..].windows(needle.len()).position(|w| w == needle).map(|i| i + from)
}

fn to_model(mailbox: &str, e: io_email::envelope::types::Envelope) -> Envelope {
    let sender = e.from.first();
    let from = sender
        .map(|a| a.name.clone().filter(|n| !n.trim().is_empty()).unwrap_or(a.email.clone()))
        .unwrap_or_else(|| "(unknown sender)".into());
    let from_email = sender.map(|a| a.email.clone()).unwrap_or_default();
    let ts = e.date.map(|d| d.timestamp()).unwrap_or(0);
    let unread = !e.flags.iter().any(|f| f.is_seen());
    let starred = e.flags.iter().any(|f| f.is_flagged()) || mailbox.eq_ignore_ascii_case(STARRED);
    let important = e.flags.iter().any(|f| f.is_important()) || mailbox.eq_ignore_ascii_case(IMPORTANT);
    let subject = if e.subject.trim().is_empty() { "(no subject)".to_string() } else { e.subject };
    Envelope {
        mailbox: mailbox.to_string(),
        id: e.id,
        message_id: e.message_id,
        from: from.into(),
        from_email: from_email.into(),
        subject: subject.into(),
        ts,
        date: crate::model::display_date(ts),
        preview: "".into(),
        body: None,
        html: None,
        unread,
        starred,
        important,
        attachments: Vec::new(),
        account: Default::default(),
        to: e
            .to
            .iter()
            .map(|a| (a.name.clone().unwrap_or_default().trim().to_string(), a.email.clone()))
            .collect(),
        thread: None,
        labels: Vec::new(),
    }
}

/// HTML-to-text until the real renderer lands: keeps paragraphs, lists,
/// tables and links (as [n] footnotes), drops styles and scripts.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Content {
    pub headers: Vec<(String, String)>,
    pub text: String,
    pub links: Vec<(String, String)>,
    pub attachments: Vec<String>,
}

pub fn parse_content(raw: &[u8]) -> Content {
    let Some(msg) = mail_parser::MessageParser::default().parse(raw) else { return Content::default() };
    let headers = msg
        .headers()
        .iter()
        .map(|h| {
            let value = raw.get(h.offset_start() as usize..h.offset_end() as usize).map(|v| String::from_utf8_lossy(v).into_owned()).unwrap_or_default();
            (h.name().to_string(), value.split_whitespace().collect::<Vec<_>>().join(" "))
        })
        .collect();
    let html = msg.html_part(0).filter(|p| p.is_text_html()).and_then(|_| msg.body_html(0)).map(|h| h.into_owned());
    let text = match &html {
        Some(h) => html_to_text(h),
        None => msg.body_text(0).map(|t| t.trim().to_string()).unwrap_or_default(),
    };
    let links = html.as_deref().map(links_in).unwrap_or_default();
    let attachments = attachment_parts(&msg, html.as_deref()).into_iter().map(|(name, _, _)| name).collect();
    Content { headers, text, links, attachments }
}

pub fn links_in(html: &str) -> Vec<(String, String)> {
    let lower = html.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some(i) = lower[pos..].find("<a") {
        let start = pos + i;
        let after = lower[start + 2..].chars().next();
        if !after.is_some_and(|c| c.is_whitespace()) {
            pos = start + 2;
            continue;
        }
        let Some(tag_end) = lower[start..].find('>').map(|e| start + e) else { break };
        let tag = &html[start..tag_end];
        let href = attr(tag, "href").unwrap_or_default();
        let close = lower[tag_end..].find("</a").map(|e| tag_end + e).unwrap_or(html.len());
        let inner = &html[tag_end + 1..close.max(tag_end + 1)];
        let text = decode_entities(&strip_tags(inner)).split_whitespace().collect::<Vec<_>>().join(" ");
        if !href.is_empty() {
            out.push((text, decode_entities(&href)));
        }
        pos = close.max(tag_end + 1);
        if out.len() >= 500 {
            break;
        }
    }
    out
}

fn attr(tag: &str, name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let mut from = 0;
    while let Some(i) = lower[from..].find(name) {
        let at = from + i;
        let before = lower[..at].chars().last();
        let rest = lower[at + name.len()..].trim_start();
        if before.is_some_and(|c| c.is_whitespace()) && rest.starts_with('=') {
            let off = tag.len() - rest.len() + 1;
            let v = tag[off..].trim_start();
            return Some(match v.chars().next() {
                Some(q @ ('"' | '\'')) => v[1..].split(q).next().unwrap_or("").to_string(),
                _ => v.split(|c: char| c.is_whitespace() || c == '>').next().unwrap_or("").to_string(),
            });
        }
        from = at + name.len();
    }
    None
}

fn strip_tags(s: &str) -> String {
    let mut out = String::new();
    let mut inside = false;
    for c in s.chars() {
        match c {
            '<' => inside = true,
            '>' => inside = false,
            c if !inside => out.push(c),
            _ => {}
        }
    }
    out
}

fn decode_entities(s: &str) -> String {
    s.replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&#39;", "'").replace("&nbsp;", " ")
}

fn html_for_quote(html: &str) -> String {
    html2text::config::with_decorator(html2text::render::TrivialDecorator::new())
        .raw_mode(true)
        .string_from_read(html.as_bytes(), 78)
        .unwrap_or_default()
}

pub fn readable_text(text: &str) -> String {
    const INVISIBLE: [char; 6] = ['\u{200b}', '\u{200c}', '\u{200d}', '\u{2060}', '\u{feff}', '\u{00ad}'];
    const ENTITIES: [(&str, &str); 9] = [
        ("&zwnj;", ""),
        ("&zwj;", ""),
        ("&shy;", ""),
        ("&#8203;", ""),
        ("&#847;", ""),
        ("&nbsp;", " "),
        ("&amp;", "&"),
        ("&lt;", "<"),
        ("&gt;", ">"),
    ];
    let mut s: String = text.chars().filter(|c| !INVISIBLE.contains(c) && *c != '\u{034f}').collect();
    for (from, to) in ENTITIES {
        s = s.replace(from, to);
    }
    let mut out: Vec<&str> = Vec::new();
    for line in s.lines().map(str::trim_end) {
        let blank = line.trim().is_empty() || line.trim().chars().all(|c| matches!(c, '|' | '-' | '─' | '_'));
        if blank {
            if out.last().is_some_and(|l| !l.is_empty()) {
                out.push("");
            }
        } else {
            out.push(line);
        }
    }
    while out.last().is_some_and(|l| l.is_empty()) {
        out.pop();
    }
    out.join("\n")
}

fn html_to_text(html: &str) -> String {
    html2text::from_read(html.as_bytes(), 100)
        .unwrap_or_else(|_| "(could not render HTML)".into())
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

/// Headless login test: `gpui-mail --check`.
pub fn check() -> Result<()> {
    let started = std::time::Instant::now();
    let account = crate::accounts::first_email();
    let mut session = Session::connect(&account)?;
    println!("Logged in as {account} in {:?}", started.elapsed());
    let boxes = session.mailboxes()?;
    println!("{} mailboxes: {}", boxes.len(), boxes.join(", "));
    let inbox = boxes.first().cloned().unwrap_or_else(|| "INBOX".into());
    let list = session.envelopes(&inbox, 5)?;
    for e in &list {
        println!("  {} | {} | {}", e.date, e.from, e.subject);
    }
    if let Some(first) = list.first() {
        let (body, html, _) = session.body(&inbox, &first.id)?;
        println!(
            "First body: {} chars text, {} chars HTML",
            body.chars().count(),
            html.map(|h| h.len()).unwrap_or(0)
        );
    }
    println!("OK in {:?}", started.elapsed());
    Ok(())
}

#[cfg(test)]
mod quote_tests {
    use super::{html_for_quote, readable_text};

    #[test]
    fn quotes_read_like_the_message() {
        let plain = "&zwnj; &zwnj;\u{200c} &nbsp;\n\n\nGrab savings &amp; more\n|\n\n\nShop\n";
        assert_eq!(readable_text(plain), "Grab savings & more\n\nShop");
        let html = r#"<p>Hi <b>there</b>,</p><p><a href="https://click.example.com/u/?qs=very-long-tracking-token">View online</a></p><table><tr><td>Shop</td><td>Deals</td></tr></table>"#;
        let q = readable_text(&html_for_quote(html));
        assert!(q.contains("Hi there,"), "{q}");
        assert!(q.contains("View online"), "{q}");
        assert!(!q.contains("click.example.com"), "links stay out of the quote: {q}");
        assert!(q.contains("Shop") && q.contains("Deals"), "{q}");
        assert!(!q.contains('[') && !q.contains('─') && !q.contains('│'), "no link brackets or table borders: {q}");
    }
}

#[cfg(test)]
mod label_tests {
    use super::{imap_literal, imap_quote, is_dropped, parse_internaldates, wire_chunks, is_interrupted, one_line, parse_gm_labels, parse_header_fetch, sent_by, thread_id, SENT_NOTE};

    #[test]
    fn commands_with_line_breaks_are_refused() {
        assert!(one_line(&format!("UID STORE 1 -X-GM-LABELS ({})", imap_quote("Receipts \"2026\""))));
        for label in ["x)\r\ngm9 UID MOVE 1:* [Gmail]/Trash", "a\nb", "a\0b"] {
            assert!(!one_line(&format!("UID STORE 1 -X-GM-LABELS ({})", imap_quote(label))));
        }
    }

    #[test]
    fn reads_internaldates() {
        let text = "* 1 FETCH (UID 812 INTERNALDATE \"24-Nov-2026 21:13:00 +0000\")\r\n\
                    * 2 FETCH (INTERNALDATE \" 4-Nov-2026 16:13:00 -0500\" UID 813)\r\n\
                    gm1 OK Success\r\n";
        let got = parse_internaldates(text);
        assert_eq!(got.get("812"), Some(&1795554780));
        assert_eq!(got.get("813"), Some(&1793826780));
    }

    #[test]
    fn non_ascii_text_goes_as_a_literal() {
        let search = format!("UID SEARCH CHARSET UTF-8 X-GM-RAW {}", imap_literal("café").unwrap());
        let chunks = wire_chunks(&["EXAMINE \"INBOX\"".into(), search]).unwrap();
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].0, b"gm0 EXAMINE \"INBOX\"\r\ngm1 UID SEARCH CHARSET UTF-8 X-GM-RAW {5}\r\n");
        assert_eq!(chunks[0].1, "gm1 ");
        assert_eq!(chunks[1].0, "café\r\n".as_bytes());
        assert!(imap_literal("a\r\nb").is_none());
    }

    #[test]
    fn line_breaks_outside_literals_are_refused() {
        for bad in ["a\r\nb", "X {3}\r\nab\r\n", "X {2}\r\nab\r\nY", "STORE (\"x{1}\r\ny\")"] {
            assert!(wire_chunks(&[bad.to_string()]).is_none(), "{}", bad.escape_debug());
        }
        let plain = wire_chunks(&[format!("SELECT {}", imap_quote("a {b} \"c\""))]).unwrap();
        assert_eq!(plain.len(), 1);
    }

    #[test]
    fn sender_match_is_the_exact_address() {
        let mut reply = String::new();
        for (uid, from) in [
            (1, "al@x.com"),
            (2, "Sal <sal@x.com>"),
            (3, "al@x.com.au"),
            (4, "\"al@x.com\" <evil@spam.io>"),
            (5, "Al <AL@X.com>"),
        ] {
            let header = format!("From: {from}\r\n\r\n");
            reply.push_str(&format!("* {uid} FETCH (UID {uid} BODY[HEADER.FIELDS (FROM)] {{{}}}\r\n{header})\r\n", header.len()));
        }
        let list = parse_header_fetch("INBOX", reply.as_bytes());
        assert_eq!(list.len(), 5);
        assert_eq!(sent_by(&list, "al@x.com"), ["1", "5"]);
    }

    #[test]
    fn connection_slots_are_capped_and_returned() {
        use super::{open_connections, Slot, MAX_CONNECTIONS};
        let acct = "cap-test@example.com";
        let held: Vec<Slot> = (0..MAX_CONNECTIONS).map(|_| Slot::take(acct).unwrap()).collect();
        assert_eq!(open_connections(acct), MAX_CONNECTIONS);
        assert!(Slot::take(acct).is_err());
        drop(held);
        assert_eq!(open_connections(acct), 0);
        assert!(Slot::take(acct).is_ok());
    }

    #[test]
    fn deletes_forever_only_in_trash_or_spam() {
        use super::{ensure_trash_or_spam, is_trash_or_spam};
        assert!(is_trash_or_spam("[Gmail]/Trash") && is_trash_or_spam("[Gmail]/Spam"));
        assert!(ensure_trash_or_spam("INBOX").is_err());
        assert!(ensure_trash_or_spam("[Gmail]/All Mail").is_err());
        assert!(ensure_trash_or_spam("Trash").is_err()); // a label called Trash isn't Gmail's Trash
    }

    #[test]
    fn knows_a_dropped_connection() {
        assert!(is_dropped(&anyhow::anyhow!("Broken pipe (os error 32)")));
        assert!(is_dropped(&anyhow::anyhow!("connection dropped before sending (Broken pipe (os error 32))")));
        // Sent, then silence or a break: never repeated.
        assert!(!is_dropped(&anyhow::anyhow!("the connection broke while Gmail was working on it; it may have gone through (Broken pipe)")));
        assert!(!is_dropped(&anyhow::anyhow!("Resource temporarily unavailable (os error 35)")));
        assert!(is_interrupted(&anyhow::anyhow!("Resource temporarily unavailable (os error 35)")));
        assert!(is_interrupted(&anyhow::anyhow!("{SENT_NOTE} (peer closed connection without sending TLS close_notify)")));
        assert!(!is_interrupted(&anyhow::anyhow!("IMAP: gm0 NO [NONEXISTENT] Unknown Mailbox")));
        assert!(!is_dropped(&anyhow::anyhow!("IMAP: gm1 NO [ALREADYEXISTS] Duplicate folder name")));
    }

    #[test]
    fn reads_gmail_labels() {
        let l = parse_gm_labels(r#"* 3 FETCH (X-GM-LABELS ("\\Important" "\\Inbox" Work "[Notion]" "Clients/Acme \"A\"") UID 812)"#);
        assert_eq!(l, vec!["\\Important", "\\Inbox", "Work", "[Notion]", "Clients/Acme \"A\""]);
        assert!(parse_gm_labels("* 3 FETCH (X-GM-LABELS () UID 1)").is_empty());
    }

    #[test]
    fn new_mail_keeps_recipients_and_labels() {
        let headers = "From: Shop <deals@shop.test>\r\nTo: Me <me@acme.test>, team@acme.test\r\nCc: \"Boss, The\" <boss@acme.test>\r\nSubject: Hi\r\nDate: Tue, 24 Nov 2026 21:13:00 +0000\r\nMessage-ID: <a1@shop.test>\r\n\r\n";
        let reply = format!(
            "* 7 FETCH (UID 812 FLAGS (\\Seen) X-GM-LABELS (\"\\\\Important\" Work \"Clients/Acme\") BODY[HEADER.FIELDS (FROM TO CC SUBJECT DATE MESSAGE-ID)] {{{}}}\r\n{headers})\r\ngm1 OK done\r\n",
            headers.len()
        );
        let list = parse_header_fetch("INBOX", reply.as_bytes());
        assert_eq!(list.len(), 1);
        let e = &list[0];
        assert_eq!((e.id.as_str(), e.from_email.as_ref(), e.unread), ("812", "deals@shop.test", false));
        assert_eq!(e.to, [("Me".into(), "me@acme.test".into()), ("".into(), "team@acme.test".into()), ("Boss, The".into(), "boss@acme.test".into())]);
        assert_eq!(e.labels, ["\\Important", "Work", "Clients/Acme"]);
        assert_eq!(e.thread, None, "no X-GM-THRID in this reply");
        assert_eq!(thread_id("* 3 FETCH (UID 9 X-GM-THRID 1791234567890123456 X-GM-LABELS ())"), Some("1791234567890123456".into()));
        assert_eq!(thread_id("* 3 FETCH (UID 9)"), None);
        assert!(e.important);
    }

    #[test]
    fn decodes_older_charsets_in_subjects() {
        let headers = "From: b@x.com\r\nSubject: Re: =?ISO-2022-JP?B?TGVkZ2VyIBskQiIqGyhCIExJTVM=?= testing\r\n\r\n";
        let reply = format!("* 1 FETCH (UID 5 BODY[HEADER.FIELDS (FROM SUBJECT)] {{{}}}\r\n{headers})\r\n", headers.len());
        let list = parse_header_fetch("INBOX", reply.as_bytes());
        assert_eq!(list[0].subject.as_ref(), "Re: Ledger \u{2192} LIMS testing");
    }

    #[test]
    fn finds_links_and_headers() {
        let html = r#"<p>Hi <A class="x" HREF="https://evil.example/login?a=1&amp;b=2">https://www.paypal.com/signin</A> and <a href='mailto:x@y.z'><b>mail</b> us</a><abbr>no</abbr></p>"#;
        assert_eq!(
            super::links_in(html),
            [
                ("https://www.paypal.com/signin".to_string(), "https://evil.example/login?a=1&b=2".to_string()),
                ("mail us".to_string(), "mailto:x@y.z".to_string()),
            ]
        );
        let raw = "From: A <a@x.com>\r\nReply-To: b@y.com\r\nAuthentication-Results: mx.google.com;\r\n dmarc=fail\r\nSubject: Hi\r\nContent-Type: text/html\r\n\r\n<a href=\"http://1.2.3.4/x\">here</a>";
        let c = super::parse_content(raw.as_bytes());
        assert!(c.headers.contains(&("Reply-To".to_string(), "b@y.com".to_string())), "{:?}", c.headers);
        assert!(c.headers.iter().any(|(k, v)| k == "Authentication-Results" && v == "mx.google.com; dmarc=fail"), "{:?}", c.headers);
        assert_eq!(c.links, [("here".to_string(), "http://1.2.3.4/x".to_string())]);
    }
}
