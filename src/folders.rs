//! Gmail folder names as the server spells them.
//!
//! The app names Gmail's own folders by their English names
//! (`[Gmail]/Trash`, `[Gmail]/All Mail`, ...). Gmail localizes them per
//! account (`[Gmail]/Papierkorb`, `[Google Mail]/Bin`), so each session
//! learns the real names from LIST's special-use flags and swaps them in
//! at the wire; everything above `Session` keeps the English ones.
//!
//! Folder and label names also go over IMAP in modified UTF-7 (RFC 3501
//! 5.1.3): "Café" is `Caf&AOk-`. io-email converts for its own calls;
//! the commands Wax writes itself convert here.

use base64::Engine as _;

const BASE64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD_NO_PAD;

/// Modified UTF-7 for an IMAP folder or label name.
pub fn encode(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut pending: Vec<u16> = Vec::new();
    let flush = |pending: &mut Vec<u16>, out: &mut String| {
        if pending.is_empty() {
            return;
        }
        let bytes: Vec<u8> = pending.iter().flat_map(|u| u.to_be_bytes()).collect();
        out.push('&');
        out.push_str(&BASE64.encode(bytes).replace('/', ","));
        out.push('-');
        pending.clear();
    };
    for c in name.chars() {
        if (' '..='~').contains(&c) {
            flush(&mut pending, &mut out);
            match c {
                '&' => out.push_str("&-"),
                c => out.push(c),
            }
        } else {
            pending.extend(c.encode_utf16(&mut [0; 2]).iter());
        }
    }
    flush(&mut pending, &mut out);
    out
}

/// Inverse of `encode`. Anything that isn't valid modified UTF-7 comes
/// back as it was.
pub fn decode(wire: &str) -> String {
    let mut out = String::with_capacity(wire.len());
    let mut rest = wire;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let Some(dash) = rest[amp..].find('-').map(|d| amp + d) else { return wire.to_string() };
        let run = &rest[amp + 1..dash];
        if run.is_empty() {
            out.push('&');
        } else {
            let Ok(bytes) = BASE64.decode(run.replace(',', "/")) else { return wire.to_string() };
            if bytes.len() % 2 != 0 {
                return wire.to_string();
            }
            let units: Vec<u16> = bytes.chunks(2).map(|p| u16::from_be_bytes([p[0], p[1]])).collect();
            let Ok(text) = String::from_utf16(&units) else { return wire.to_string() };
            out.push_str(&text);
        }
        rest = &rest[dash + 1..];
    }
    out.push_str(rest);
    out
}

/// The app's name for each special-use flag Gmail sets.
const SPECIAL: [(&str, &str); 7] = [
    ("\\All", crate::mail::ALL_MAIL),
    ("\\Drafts", crate::mail::DRAFTS),
    ("\\Flagged", crate::mail::STARRED),
    ("\\Important", crate::mail::IMPORTANT),
    ("\\Junk", crate::mail::SPAM),
    ("\\Sent", crate::mail::SENT),
    ("\\Trash", crate::mail::TRASH),
];

/// Gmail's folders whose real name differs from the app's: (app's name,
/// server's name, decoded). Empty for English accounts.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Names(Vec<(&'static str, String)>);

impl Names {
    /// Read a `LIST "" "*"` response.
    pub fn from_list(response: &str) -> Self {
        let mut out = Vec::new();
        for line in response.lines() {
            let Some(rest) = line.strip_prefix("* LIST (") else { continue };
            let Some((flags, rest)) = rest.split_once(')') else { continue };
            let Some((_, app)) = SPECIAL.iter().find(|(flag, _)| flags.split_whitespace().any(|f| f.eq_ignore_ascii_case(flag))) else {
                continue;
            };
            let Some(name) = list_name(rest) else { continue };
            let name = decode(&name);
            if name != *app {
                out.push((*app, name));
            }
        }
        Names(out)
    }

    /// The server's name for `name` (decoded).
    pub fn on_server<'a>(&'a self, name: &'a str) -> &'a str {
        self.0.iter().find(|(app, _)| *app == name).map_or(name, |(_, server)| server.as_str())
    }

    /// The app's name for a folder the server listed.
    pub fn in_app(&self, name: String) -> String {
        match self.0.iter().find(|(_, server)| server.eq_ignore_ascii_case(&name)) {
            Some((app, _)) => app.to_string(),
            None => name,
        }
    }

    /// Parent folders of Gmail's own ones (`[Google Mail]`), which hold
    /// nothing themselves.
    pub fn parents(&self) -> Vec<String> {
        self.0.iter().filter_map(|(_, server)| server.split_once('/').map(|(p, _)| p.to_string())).collect()
    }
}

/// The folder name at the end of a LIST line, after its delimiter.
fn list_name(rest: &str) -> Option<String> {
    let rest = rest.trim_start();
    let rest = if let Some(r) = rest.strip_prefix('"') {
        let close = r.find('"')?;
        &r[close + 1..]
    } else {
        rest.strip_prefix("NIL")?
    };
    let name = rest.trim();
    if let Some(quoted) = name.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = quoted.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => out.push(chars.next()?),
                '"' => return Some(out),
                c => out.push(c),
            }
        }
        None
    } else {
        (!name.is_empty() && !name.starts_with('{')).then(|| name.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::{decode, encode, Names};

    #[test]
    fn modified_utf7_round_trips() {
        for (plain, wire) in [
            ("INBOX", "INBOX"),
            ("Café", "Caf&AOk-"),
            ("A&B", "A&-B"),
            ("[Gmail]/Messages envoyés", "[Gmail]/Messages envoy&AOk-s"),
            ("日本語", "&ZeVnLIqe-"),
            ("😀 fun", "&2D3eAA- fun"),
        ] {
            assert_eq!(encode(plain), wire, "{plain}");
            assert_eq!(decode(wire), plain, "{wire}");
        }
        assert_eq!(decode("broken&AOk"), "broken&AOk");
    }

    #[test]
    fn learns_localized_gmail_folders() {
        let list = "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n\
            * LIST (\\HasChildren \\Noselect) \"/\" \"[Google Mail]\"\r\n\
            * LIST (\\All \\HasNoChildren) \"/\" \"[Google Mail]/Alle Nachrichten\"\r\n\
            * LIST (\\HasNoChildren \\Trash) \"/\" \"[Google Mail]/Papierkorb\"\r\n\
            * LIST (\\HasNoChildren \\Sent) \"/\" \"[Google Mail]/Gesendet\"\r\n\
            * LIST (\\HasNoChildren \\Junk) \"/\" \"[Google Mail]/Spam\"\r\n\
            * LIST (\\HasNoChildren) \"/\" \"Caf&AOk-\"\r\n\
            gm0 OK Success\r\n";
        let names = Names::from_list(list);
        assert_eq!(names.on_server(crate::mail::TRASH), "[Google Mail]/Papierkorb");
        assert_eq!(names.on_server(crate::mail::ALL_MAIL), "[Google Mail]/Alle Nachrichten");
        assert_eq!(names.on_server("Café"), "Café");
        assert_eq!(names.in_app("[Google Mail]/Gesendet".into()), crate::mail::SENT);
        assert_eq!(names.in_app("Work".into()), "Work");
        assert!(names.parents().iter().all(|p| p == "[Google Mail]"));
    }

    #[test]
    fn english_accounts_need_nothing() {
        let list = "* LIST (\\HasNoChildren \\Trash) \"/\" \"[Gmail]/Trash\"\r\n* LIST (\\All \\HasNoChildren) \"/\" \"[Gmail]/All Mail\"\r\n";
        assert_eq!(Names::from_list(list), Names::default());
    }
}
