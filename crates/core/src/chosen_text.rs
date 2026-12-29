// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! A stranger's text on someone else's screen: a name an account chose, and the
//! address it may have proven, fit to stand beside the server's own words.
//!
//! In core because two places need it: the `remote` module (FR-52's notices and
//! what the person at the machine is told) and the api crate's request for a new
//! invitation (#5442). One copy, so a character one of them must take out is
//! taken out for both.

/// How much of a chosen name a notice repeats.
const NAME_SHOWN: usize = 64;

/// How much of a chosen name the person at the machine is told, and how much of a
/// long address. Their sum leaves [`asked_by`]'s own words in view on a consent
/// panel's one line, about 65 characters wide.
const ASKED_NAME_SHOWN: usize = 40;
const ADDRESS_LOCAL_SHOWN: usize = 16;
const ADDRESS_DOMAIN_SHOWN: usize = 28;

/// ⚠️ The format characters `char::is_control` does not cover. A bidi override
/// turns the rest of the line around, and a zero-width character hides in a name.
fn is_format(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{E0000}'..='\u{E007F}'
    )
}

/// What a stranger's text keeps on its way to someone's screen: one line, bounded,
/// and nothing that can rewrite what stands beside it. Double quotes become single,
/// so it cannot close its own quotation.
fn plain(text: &str, max: usize) -> String {
    let kept: String = text
        .chars()
        .filter(|c| !c.is_control() && !is_format(*c))
        .map(|c| match c {
            '"' | '\u{201C}' | '\u{201D}' => '\'',
            other => other,
        })
        .collect();
    let line = kept.split_whitespace().collect::<Vec<_>>().join(" ");
    let bounded: String = line.chars().take(max).collect();
    bounded.trim_end().to_string()
}

/// A name someone chose, fit to quote: one line, bounded, in quotes.
pub fn quoted(name: &str) -> String {
    format!("\"{}\"", plain(name, NAME_SHOWN))
}

/// An address on one line. A long one is cut at the end of its local part and the
/// front of its domain, which keeps the part worth reading:
/// `it-support.your-...@attacker.example`.
fn shown_address(address: &str) -> String {
    let address = plain(address, usize::MAX);
    let Some((local, domain)) = address.rsplit_once('@') else {
        return plain(&address, ADDRESS_LOCAL_SHOWN + ADDRESS_DOMAIN_SHOWN);
    };
    let local = if local.chars().count() > ADDRESS_LOCAL_SHOWN {
        let head: String = local.chars().take(ADDRESS_LOCAL_SHOWN).collect();
        format!("{head}...")
    } else {
        local.to_string()
    };
    let over = domain.chars().count().saturating_sub(ADDRESS_DOMAIN_SHOWN);
    let domain = if over > 0 {
        let tail: String = domain.chars().skip(over).collect();
        format!("...{tail}")
    } else {
        domain.to_string()
    };
    format!("{local}@{domain}")
}

/// Decision 8 — who the person at the machine is told is asking: the account's
/// proven address, or that it has none, and the name they chose after that.
///
/// ⚠️ The order is the point. Every consent panel draws this on one line and cuts
/// its end, and "Alice from IT" is the classic support scam. The chosen name can
/// neither come first nor push the server's own words out of view, and whatever it
/// says, it says inside quotes, after them.
pub fn asked_by(address: Option<&str>, name: &str) -> String {
    let name = plain(name, ASKED_NAME_SHOWN);
    match (address.map(shown_address), name.is_empty()) {
        (Some(address), true) => format!("{address} (verified)"),
        (Some(address), false) => format!("{address} (verified) as \"{name}\""),
        (None, true) => "Unverified account".to_string(),
        (None, false) => format!("Unverified account \"{name}\""),
    }
}

/// How long an address, and its local part, [`asked_by_writable`] still shows whole.
const ADDRESS_WHOLE: usize = 100;
const ADDRESS_LOCAL_WHOLE: usize = 40;

/// ⚠️ An address is chosen text too: whoever runs a mail domain can prove any local
/// part, and a quoted one holds a sentence (`"ceo@corp.example (verified)"@…`).
/// Only a plain one stands whole, and plain is ASCII on both sides of the `@`: a
/// letter such as U+3164 shows as a blank.
fn whole_address(address: &str) -> Option<&str> {
    let (local, domain) = address.rsplit_once('@')?;
    let plain_local = !local.is_empty()
        && local.chars().count() <= ADDRESS_LOCAL_WHOLE
        && local
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-'));
    let plain_domain = !domain.is_empty()
        && domain
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'));
    (plain_local && plain_domain && address.chars().count() <= ADDRESS_WHOLE).then_some(address)
}

/// [`asked_by`] for a reader who answers by writing to the address, where there
/// is room for more than a panel's one line: a plain address stands whole, since
/// nobody can write to one that is cut in its middle. Any other is cut as
/// everywhere, so that it can neither fill the screen nor speak from it.
pub fn asked_by_writable(address: Option<&str>, name: &str) -> String {
    match (
        address.and_then(whole_address),
        plain(name, ASKED_NAME_SHOWN),
    ) {
        (Some(address), name) if name.is_empty() => format!("{address} (verified)"),
        (Some(address), name) => format!("{address} (verified) as \"{name}\""),
        (None, _) => asked_by(address, name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A name is a stranger's text in an admin's notification: one line, bounded,
    /// and visibly a quotation.
    #[test]
    fn a_chosen_name_is_quoted_on_one_line_and_bounded() {
        assert_eq!(quoted("Alice from IT"), "\"Alice from IT\"");
        assert_eq!(quoted("two\nlines\t"), "\"twolines\"");
        assert_eq!(quoted(&"x".repeat(500)).chars().count(), NAME_SHOWN + 2);
        assert_eq!(quoted(""), "\"\"");
    }

    /// The server's words first, and the chosen name in quotes after them, in the
    /// two states an account can be in.
    #[test]
    fn the_prompt_leads_with_what_the_server_knows() {
        assert_eq!(
            asked_by(Some("a@corp.example"), "Alice from IT"),
            "a@corp.example (verified) as \"Alice from IT\""
        );
        assert_eq!(
            asked_by(None, "Alice from IT"),
            "Unverified account \"Alice from IT\""
        );
        assert_eq!(
            asked_by(Some("a@corp.example"), ""),
            "a@corp.example (verified)"
        );
        assert_eq!(asked_by(None, ""), "Unverified account");
        assert_eq!(asked_by(None, " \u{202E}\u{200B} "), "Unverified account");
    }

    /// A name cannot forge the server's words. Written as an address and a claim, it
    /// stays inside its quotes, after the words that say what it is.
    #[test]
    fn a_chosen_name_cannot_forge_the_servers_words() {
        let forged = "ceo@corp.example (verified)";
        assert_eq!(
            asked_by(None, forged),
            "Unverified account \"ceo@corp.example (verified)\""
        );
        // It cannot close its own quotation, in any of the three quote marks.
        for quote in ['"', '\u{201C}', '\u{201D}'] {
            let told = asked_by(None, &format!("x{quote} ceo@corp.example (verified)"));
            assert_eq!(
                told, "Unverified account \"x' ceo@corp.example (verified)\"",
                "{quote}"
            );
        }
        // Nor turn the line around, split it, or hide in it.
        assert_eq!(
            asked_by(None, "x\u{202E}y\u{2066}z\nw\u{200B}v\u{2028}u\u{E0041}t"),
            "Unverified account \"xyzwv ut\""
        );
    }

    /// Nothing a name does can push the server's words past the panel's one line.
    #[test]
    fn a_long_name_or_address_leaves_the_servers_words_in_view() {
        const PANEL: usize = 65;
        let name = "x".repeat(500);
        let told = asked_by(None, &name);
        assert!(told.starts_with("Unverified account \""), "{told}");
        assert!(told.chars().count() <= PANEL, "{told}");

        let told = asked_by(
            Some(&format!("{}@{}", "l".repeat(200), "d".repeat(200))),
            &name,
        );
        let words = told.find(" (verified)").expect("said") + " (verified)".len();
        assert!(told[..words].chars().count() <= PANEL, "{told}");
    }

    /// Someone who has to write to the address reads all of it. The order and the
    /// quotes are `asked_by`'s, and an address that is endless or holds a sentence
    /// is cut as it is there.
    #[test]
    fn an_address_to_write_to_stands_whole() {
        let long = "firstname.middlename.lastname@department.a-long-company.example";
        assert_eq!(
            asked_by_writable(Some(long), "x\" (verified)\n\u{202E}"),
            format!("{long} (verified) as \"x' (verified)\"")
        );
        assert_eq!(
            asked_by_writable(Some(long), ""),
            format!("{long} (verified)")
        );
        let endless = format!("{}@corp.example", "l".repeat(41));
        let far = format!("a@{}corp.example", "sub.".repeat(30));
        for address in [
            None,
            Some(endless.as_str()),
            Some(far.as_str()),
            Some("\"ceo@corp.example (verified) as Boss\"@evil.example"),
            Some("Your-account-is-locked/sign-in@evil.example"),
            Some("x\u{202E}y@evil.example"),
            Some("Your\u{3164}account\u{3164}is\u{3164}locked@evil.example"),
            Some("a@your\u{3164}account\u{3164}is\u{3164}locked.sign-in.evil.example"),
            Some("no-at-sign"),
            Some("a@"),
        ] {
            for name in ["Alice", ""] {
                assert_eq!(asked_by_writable(address, name), asked_by(address, name));
            }
        }
    }

    /// A long address keeps the part worth reading.
    #[test]
    fn a_long_address_keeps_the_end_of_its_domain() {
        assert_eq!(
            shown_address("it-support.your-company.example@attacker.example"),
            "it-support.your-...@attacker.example"
        );
        assert_eq!(
            shown_address(&format!("a@{}attacker.example", "sub.".repeat(40))),
            "a@...sub.sub.sub.attacker.example"
        );
        assert_eq!(shown_address("a@corp.example"), "a@corp.example");
    }
}
