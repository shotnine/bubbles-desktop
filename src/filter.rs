//! Keeps verification codes and spam out of the main list of chats. Nothing
//! is deleted: such chats have lists of their own.

use std::path::PathBuf;
use std::sync::LazyLock;

use regex::Regex;

use crate::store::ChatSummary;

/// The list a chat belongs in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Folder {
    #[default]
    Messages,
    Codes,
    Spam,
    /// Behind the passcode.
    Hidden,
}

impl Folder {
    pub const ALL: [Folder; 4] = [Folder::Messages, Folder::Codes, Folder::Spam, Folder::Hidden];

    pub fn name(self) -> &'static str {
        match self {
            Folder::Messages => "Messages",
            Folder::Codes => "Codes",
            Folder::Spam => "Spam",
            Folder::Hidden => "Hidden",
        }
    }
}

fn off_marker() -> PathBuf {
    glib::user_data_dir().join("bubbles").join("filter_off")
}

pub fn is_on() -> bool {
    !off_marker().exists()
}

pub fn set_on(on: bool) {
    let path = off_marker();
    let done = if on { std::fs::remove_file(&path) } else { std::fs::write(&path, "") };
    match done {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => log::warn!("cannot save the filter choice: {e}"),
        _ => {}
    }
}

/// Where `chat` goes by its newest message. `known`: the sender is in
/// Contacts. What the user chose for the chat always wins, and people they
/// know or have written to are never filtered.
pub fn folder_of(chat: &ChatSummary, known: impl FnOnce() -> bool) -> Folder {
    if chat.hidden {
        return Folder::Hidden;
    }
    if !is_on() {
        return Folder::Messages;
    }
    by_content(chat, known)
}

fn by_content(chat: &ChatSummary, known: impl FnOnce() -> bool) -> Folder {
    match chat.folder.as_deref() {
        Some("spam") => return Folder::Spam,
        Some(_) => return Folder::Messages,
        None => {}
    }
    if chat.is_group || chat.pinned.is_some() || chat.replied {
        return Folder::Messages;
    }
    let Some(last) = chat.last_message.as_ref().filter(|m| !m.is_from_me) else { return Folder::Messages };
    let text = last.text.as_deref().unwrap_or_default();
    let folder = by_text(text, last.sender.as_deref());
    if folder == Folder::Messages || known() { Folder::Messages } else { folder }
}

/// What a stranger's text is. Remembered, since the whole list is gone through
/// whenever a message arrives.
fn by_text(text: &str, sender: Option<&str>) -> Folder {
    use std::hash::{BuildHasher, RandomState};
    thread_local! {
        static SEEN: (RandomState, std::cell::RefCell<std::collections::HashMap<u64, Folder>>) = Default::default();
    }
    SEEN.with(|(hasher, seen)| {
        let key = hasher.hash_one((text, sender));
        if let Some(folder) = seen.borrow().get(&key) {
            return *folder;
        }
        let folder = if code_in(text).is_some() {
            Folder::Codes
        } else if is_spam(text, sender) {
            Folder::Spam
        } else {
            Folder::Messages
        };
        let mut seen = seen.borrow_mut();
        if seen.len() > 20_000 {
            seen.clear();
        }
        seen.insert(key, folder);
        folder
    })
}

/// The verification code in a text, if it is there to deliver one.
pub fn code_in(text: &str) -> Option<String> {
    static ABOUT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)\b(verification|verify|security|access|login|log-in|sign-?in|confirmation|authentication|authorization|activation|one[- ]?time|2fa|temporary)\b.{0,40}\b(code|pin|passcode|password|number)\b|\b(code|pin|passcode|password)\b.{0,25}\b(is|to (verify|confirm|log|sign)|for)\b|\b(otp|passcode|one[- ]?time (code|password|pin))\b|\bis your\b.{0,40}\b(code|pin|passcode|password)\b|\bcode\s*:",
        )
        .unwrap()
    });
    static CODE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[A-Z]{1,3}-\d{4,8}|\d{3}[- ]\d{3}|\d{4,8}").unwrap());
    // Codes to spend rather than to sign in with.
    static OFFER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(promo|coupon|discount|voucher|zip|gate|door|qr|area|dress)[- ]?code\b|\buse code\b|% off\b|\bcheckout\b").unwrap()
    });
    let text = text.trim();
    if text.len() > 600 || OFFER.is_match(text) {
        return None;
    }
    let about = ABOUT.find(text)?;
    CODE.find_iter(text)
        .filter(|m| {
            let before = text[..m.start()].chars().next_back();
            let after = text[m.end()..].chars().next();
            let mut rest = text[m.end()..].chars().skip(1);
            // Part of a phone number, a price, a longer number or an address.
            !before.is_some_and(|c| c.is_alphanumeric() || "$€£+/#*.-(_=".contains(c))
                && !after.is_some_and(|c| c.is_alphanumeric() || "/-_%".contains(c))
                && !(after == Some('.') && rest.next().is_some_and(char::is_alphanumeric))
                && !text[..m.start()].to_lowercase().trim_end().ends_with("ending in")
        })
        // The number nearest to the words about it.
        .min_by_key(|m| {
            if m.start() >= about.end() {
                m.start() - about.end()
            } else {
                about.start().saturating_sub(m.end())
            }
        })
        .map(|m| m.as_str().chars().filter(|c| *c != ' ').collect::<String>())
        .map(|c| if c.contains(|x: char| x.is_ascii_uppercase()) { c } else { c.replace('-', "") })
}

/// Whether a stranger's text reads as a scam. It takes a telltale story
/// together with a link or a call to answer, since real notices often have
/// just one of them.
pub fn is_spam(text: &str, sender: Option<&str>) -> bool {
    static STORY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\b(unpaid|outstanding|overdue) (toll|balance|traffic|ticket|fine)|\btoll (violation|balance|invoice|notice|charge)",
            r"|\b(e-?zpass|sunpass|fastrak|txtag|dmv)\b.{0,120}\b(pay|penalt|suspen|unpaid|settle|avoid)",
            r"|\b(usps|package|parcel|shipment|delivery)\b.{0,120}\b(incomplete|incorrect|invalid|cannot be delivered|could not be delivered|unable to deliver|on hold|held at|suspended|update your address|confirm your address)\b",
            r"|\b(account|card|apple id|icloud|paypal|netflix|amazon)\b.{0,60}\b(suspended|locked|restricted|will be (closed|deactivated|charged))\b",
            r"|\byou('ve| have)? (won|been (selected|chosen))\b|\bclaim your (prize|reward|gift|refund|bonus)\b",
            r"|\b(remote|part[- ]?time|online|flexible) (job|position|work|role)\b.{0,200}(\$|\b(per|a) (day|hour|week)\b|\bdaily\b)",
            r"|\b(guaranteed (returns|profit)|crypto(currency)? (investment|signals|trading)|trading (group|signals))\b",
            r"|\b(whatsapp|telegram)\b.{0,60}\b(recruit|job|salary|investment|hiring)",
        ))
        .unwrap()
    });
    static CALL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)https?://|\b[a-z0-9-]+\.(com|net|org|top|xyz|vip|cc|icu|info|life|shop|site|online|click|link|live|cn|ru|me|co|us|ly)\b|\breply (with )?.{0,3}(y|yes|1|interested)\b|\b(whatsapp|telegram)\b|\bcontact (me|us)\b",
        )
        .unwrap()
    });
    // Real delivery and bank texts come from short numbers.
    let short = sender.and_then(|s| s.strip_prefix("tel:")).is_some_and(|n| {
        (3..=6).contains(&n.len()) && n.chars().all(|c| c.is_ascii_digit())
    });
    let text: String = text.replace(['\u{2019}', '\u{2018}'], "'").split_whitespace().collect::<Vec<_>>().join(" ");
    crate::spam::is_funding_offer(&text) || (!short && STORY.is_match(&text) && CALL.is_match(&text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::LastMessage;

    #[test]
    fn finds_the_code() {
        for (text, code) in [
            ("Your verification code is 482913. Don't share it.", "482913"),
            ("G-739201 is your Google verification code.", "G-739201"),
            ("482-913 is your Instagram login code", "482913"),
            ("Use 5521 to verify your account. Your one-time code expires in 10 minutes", "5521"),
            ("Bank: your card ending in 4417. One-time passcode: 90817234", "90817234"),
            ("Your code is: 123 456", "123456"),
            ("[TikTok] 8841 is your verification code, valid for 5 minutes", "8841"),
            ("PayPal: 773120 is your security code. Call 1-888-221-1161 if this wasn't you", "773120"),
        ] {
            assert_eq!(code_in(text).as_deref(), Some(code), "{text}");
        }
    }

    #[test]
    fn leaves_other_numbers_alone() {
        for text in [
            "Use code SAVE2024 for 20% off at checkout",
            "Your appointment is on 12/14 at 1530",
            "Your order 88213345 has shipped",
            "Call me at 617-555-0199, the gate code is 4471",
            "The security deposit is $1500",
            "See you at 1200 Main St",
            "Your verification code expired. Visit https://example.com/123456",
            "",
        ] {
            assert_eq!(code_in(text), None, "{text}");
        }
    }

    #[test]
    fn tells_scams_from_real_notices() {
        let stranger = Some("tel:+639171234567");
        for text in [
            "E-ZPass: You have an unpaid toll balance. Pay now to avoid penalties: https://ezpass-pay.top/i",
            "USPS: Your package cannot be delivered due to an incorrect address. Update: usps-help.vip",
            "Congratulations, you have been selected! Claim your prize at win-big.xyz",
            "Hi, I'm Anna from HR. We offer a remote job, $300 per day. Reply YES or contact me on WhatsApp",
        ] {
            assert!(is_spam(text, stranger), "{text}");
        }
        for text in [
            "Your package was delivered to the front door. https://ups.com/track",
            "Hey, it's Sam from work, new number! Lunch tomorrow?",
            "Reminder: your dentist appointment is Tuesday at 3. Reply YES to confirm",
            "Your table is ready",
            "I got a remote job! $300 per day, can you believe it",
        ] {
            assert!(!is_spam(text, stranger), "{text}");
        }
        let notice = "FedEx: your delivery is on hold, see fedex.com/hold";
        assert!(!is_spam(notice, Some("tel:46339")), "short numbers are businesses");
    }

    #[test]
    fn people_and_choices_come_first() {
        let chat = |text: &str| ChatSummary {
            last_message: Some(LastMessage { text: Some(text.into()), ..Default::default() }),
            ..Default::default()
        };
        let code = chat("Your verification code is 482913");
        assert_eq!(by_content(&code, || false), Folder::Codes);
        assert_eq!(by_content(&code, || true), Folder::Messages, "a contact");
        assert_eq!(by_content(&ChatSummary { replied: true, ..code.clone() }, || false), Folder::Messages);
        assert_eq!(by_content(&ChatSummary { pinned: Some(0), ..code.clone() }, || false), Folder::Messages);
        assert_eq!(by_content(&ChatSummary { is_group: true, ..code.clone() }, || false), Folder::Messages);
        assert_eq!(by_content(&ChatSummary { folder: Some("inbox".into()), ..code }, || false), Folder::Messages);
        assert_eq!(by_content(&ChatSummary { folder: Some("spam".into()), ..chat("hi") }, || true), Folder::Spam);
        assert_eq!(by_content(&chat("hi"), || false), Folder::Messages);
        let hidden = ChatSummary { hidden: true, folder: Some("spam".into()), replied: true, ..chat("hi") };
        assert_eq!(folder_of(&hidden, || true), Folder::Hidden, "above all else");
    }

    /// Counts what the filter does to a real database, for trying out the
    /// rules: BUBBLES_FILTER_DB=copy.db cargo test counts_on_real -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "needs a database"]
    async fn counts_on_real_chats() {
        let path = std::env::var("BUBBLES_FILTER_DB").unwrap();
        let store = crate::store::Store::open(std::path::Path::new(&path)).await.unwrap();
        let contacts = store.all_contacts().await.unwrap();
        for _ in 0..3 {
            let t = std::time::Instant::now();
            let chats = store.chats().await.unwrap();
            let query = t.elapsed();
            let mut counts = [0; 3];
            for c in &chats {
                let known = || c.participants.iter().any(|p| crate::contacts::find_contact(&contacts, p).is_some());
                counts[by_content(c, known) as usize] += 1;
            }
            println!("{} chats {counts:?}, query {query:?}, sorting {:?}", chats.len(), t.elapsed() - query);
        }
    }
}
