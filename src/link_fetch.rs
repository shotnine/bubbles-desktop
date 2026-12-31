//! Title and picture of a web page, for a link that came without a preview.
//!
//! Only ever called for a link the user asked about: the site learns that
//! somebody opened it, and some links do something when opened. The page is
//! text to us, nothing in it is run. A link is a stranger's input, so it can't
//! lead to this computer or the network at home, and all sizes are limited.

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result};
use regex::Regex;
use reqwest::Url;

const PAGE_LIMIT: usize = 1024 * 1024;
const PICTURE_LIMIT: usize = 6 * 1024 * 1024;

#[derive(Debug, Default, PartialEq)]
pub struct Page {
    /// Where it led in the end.
    pub url: String,
    pub title: String,
    pub summary: Option<String>,
    /// The picture's file and size.
    pub picture: Option<(PathBuf, u32, u32)>,
}

/// Whether an address is on the open internet.
fn public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(a == 0 || a == 10 || a == 127 || a >= 224
                || (a == 100 && (64..128).contains(&b))
                || (a == 169 && b == 254)
                || (a == 172 && (16..32).contains(&b))
                || (a == 192 && b == 168)
                || (a == 192 && b == 0 && (c == 0 || c == 2))
                || (a == 198 && (b == 18 || b == 19 || (b == 51 && c == 100)))
                || (a == 203 && b == 0 && c == 113))
        }
        // Global addresses are 2000::/3. Those that wrap an IPv4 one (6to4,
        // Teredo) and the ones for documentation aren't needed.
        IpAddr::V6(ip) => {
            let s = ip.segments();
            s[0] & 0xe000 == 0x2000 && s[0] != 0x2002 && !(s[0] == 0x2001 && (s[1] == 0 || s[1] == 0xdb8))
        }
    }
}

/// Looks names up, but hides addresses that aren't public. This is where the
/// connection gets its address, so a name can't change in between.
struct PublicOnly;

impl reqwest::dns::Resolve for PublicOnly {
    fn resolve(&self, name: hyper::client::connect::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let found = tokio::net::lookup_host((name.as_str(), 0)).await?;
            let good: Vec<SocketAddr> = found.filter(|a| public(a.ip())).collect();
            if good.is_empty() {
                return Err("no public address".into());
            }
            Ok(Box::new(good.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Encrypted, by name, on the usual port, and without a password in it.
fn allowed(url: &Url) -> bool {
    url.scheme() == "https"
        && url.domain().is_some_and(|d| d.contains('.'))
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
}

fn address(link: &str) -> Result<Url> {
    let link = link.trim();
    let bare = link.split_once("://").map_or(link, |(_, rest)| rest);
    let url = Url::parse(&format!("https://{bare}")).context("This link isn't valid.")?;
    anyhow::ensure!(allowed(&url), "Bubbles doesn't load previews from this kind of address.");
    Ok(url)
}

fn client() -> Result<reqwest::Client> {
    let only_allowed = reqwest::redirect::Policy::custom(|next| {
        if next.previous().len() > 6 {
            next.error("too many redirects")
        } else if allowed(next.url()) {
            next.follow()
        } else {
            next.error("led to an address that isn't allowed")
        }
    });
    Ok(reqwest::Client::builder()
        .dns_resolver(Arc::new(PublicOnly))
        // A proxy would look the name up itself.
        .no_proxy()
        .redirect(only_allowed)
        .referer(false)
        .https_only(true)
        .connect_timeout(std::time::Duration::from_secs(6))
        .timeout(std::time::Duration::from_secs(15))
        .user_agent("Mozilla/5.0 (compatible; LinkPreview/1.0)")
        .build()?)
}

/// The start of a file, up to `limit`, and whether that is all of it.
async fn read(mut from: reqwest::Response, limit: usize) -> Result<(Vec<u8>, bool)> {
    let mut all = Vec::new();
    while let Some(part) = from.chunk().await? {
        if all.len() + part.len() > limit {
            all.extend_from_slice(&part[..limit - all.len()]);
            return Ok((all, false));
        }
        all.extend_from_slice(&part);
    }
    Ok((all, true))
}

/// `&amp;` and the like, in one pass.
fn plain(text: &str) -> String {
    static ENTITY: OnceLock<Regex> = OnceLock::new();
    let entity = ENTITY.get_or_init(|| Regex::new(r"&(#[0-9]{1,7}|#[xX][0-9a-fA-F]{1,6}|[a-zA-Z]{2,8});").unwrap());
    let text = entity.replace_all(text, |c: &regex::Captures| {
        let code = |n: Result<u32, _>| n.ok().and_then(char::from_u32).map(String::from).unwrap_or_default();
        match &c[1] {
            "amp" => "&".into(),
            "lt" => "<".into(),
            "gt" => ">".into(),
            "quot" => "\"".into(),
            "apos" | "rsquo" | "lsquo" => "'".into(),
            "nbsp" => " ".into(),
            "ndash" | "mdash" => "–".into(),
            "hellip" => "…".into(),
            n if n.starts_with("#x") || n.starts_with("#X") => code(u32::from_str_radix(&n[2..], 16)),
            n if n.starts_with('#') => code(n[1..].parse()),
            _ => c[0].to_string(),
        }
    });
    // Without invisible characters, some of which turn text around.
    let hidden = |c: &char| matches!(*c as u32, 0x200b..=0x200f | 0x202a..=0x202e | 0x2060..=0x206f | 0xfeff);
    let text: String = text.chars().filter(|c| !hidden(c)).map(|c| if c.is_control() { ' ' } else { c }).collect();
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match text.char_indices().nth(240) {
        Some((end, _)) => format!("{}…", text[..end].trim_end()),
        None => text,
    }
}

/// Title, summary, and the picture's address.
fn describe(html: &str) -> (Option<String>, Option<String>, Option<String>) {
    static META: OnceLock<[Regex; 3]> = OnceLock::new();
    let [meta, attribute, title] = META.get_or_init(|| {
        [
            Regex::new(r#"(?is)<meta\b((?:"[^"]*"|'[^']*'|[^'">])*)>"#).unwrap(),
            Regex::new(r#"(?is)([a-z:_-]+)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'>]+))"#).unwrap(),
            Regex::new(r"(?is)<title\b[^>]*>(.*?)</title>").unwrap(),
        ]
    });
    let mut found = std::collections::BTreeMap::new();
    for tag in meta.captures_iter(html) {
        let (mut name, mut content) = (None, None);
        for a in attribute.captures_iter(&tag[1]) {
            let value = a.get(2).or(a.get(3)).or(a.get(4)).map_or("", |v| v.as_str());
            match a[1].to_lowercase().as_str() {
                "property" | "name" => name = Some(value.to_lowercase()),
                "content" => content = Some(value.to_string()),
                _ => {}
            }
        }
        if let (Some(name), Some(content)) = (name, content.filter(|c| !c.trim().is_empty())) {
            found.entry(name).or_insert(content);
        }
    }
    let first = |names: &[&str]| names.iter().find_map(|n| found.get(*n)).cloned();
    (
        first(&["og:title", "twitter:title"])
            .or_else(|| title.captures(html).map(|t| t[1].to_string()))
            .map(|t| plain(&t))
            .filter(|t| !t.is_empty()),
        first(&["og:description", "twitter:description", "description"]).map(|t| plain(&t)).filter(|t| !t.is_empty()),
        first(&["og:image:secure_url", "og:image", "og:image:url", "twitter:image", "twitter:image:src"])
            .map(|u| u.trim().replace("&amp;", "&")),
    )
}

fn is_picture(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xff, 0xd8, 0xff])
        || bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || (bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"))
}

/// Fetch a picture and keep a small copy that we made ourselves in `dir`.
async fn picture(http: &reqwest::Client, url: Url, dir: &Path) -> Result<(PathBuf, u32, u32)> {
    anyhow::ensure!(allowed(&url), "address not allowed");
    let (bytes, whole) = read(http.get(url).send().await?.error_for_status()?, PICTURE_LIMIT).await?;
    anyhow::ensure!(whole && is_picture(&bytes), "not a picture, or too large");
    if let Some((w, h)) = crate::image::image_dimensions_from_bytes(&bytes) {
        anyhow::ensure!(w <= 10_000 && h <= 10_000 && u64::from(w) * u64::from(h) <= 50_000_000, "too many pixels");
    }
    let to = dir.join(format!("{}.png", uuid::Uuid::new_v4()));
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&dir)?;
        let raw = to.with_extension("part");
        std::fs::write(&raw, &bytes)?;
        // GTK decodes photos in a sandbox.
        let small = crate::image::decode_image_rgba(&raw, Some(600));
        let _ = std::fs::remove_file(&raw);
        let small = small.map_err(|e| anyhow::anyhow!("{e}"))?;
        crate::image::save_png(&small, &to).map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok((to, small.width, small.height))
    })
    .await?
}

pub async fn fetch(link: &str, dir: &Path) -> Result<Page> {
    let http = client()?;
    let answer = match http.get(address(link)?).send().await.and_then(|a| a.error_for_status()) {
        Ok(answer) => answer,
        // Without the address: the log isn't the place for it.
        Err(e) => {
            log::info!("link preview: {}", e.without_url());
            anyhow::bail!("The site couldn't be reached safely, or didn't answer.");
        }
    };
    let url = answer.url().clone();
    let kind = answer.headers().get("content-type").and_then(|t| t.to_str().ok()).unwrap_or_default().to_lowercase();
    anyhow::ensure!(kind.contains("html"), "This link isn't a web page, so there is no preview.");
    let (html, _) = read(answer, PAGE_LIMIT).await.map_err(|_| anyhow::anyhow!("The site stopped answering."))?;
    let (title, summary, image) = describe(&String::from_utf8_lossy(&html));
    let title = title.context("This page doesn't offer a preview.")?;
    let picture = match image.and_then(|i| url.join(&i).ok()) {
        Some(at) => picture(&http, at, dir).await.inspect_err(|_| log::info!("link preview: no usable picture")).ok(),
        None => None,
    };
    Ok(Page { url: url.to_string(), title, summary, picture })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_cannot_lead_home() {
        for home in ["127.0.0.1", "10.1.2.3", "192.168.1.1", "172.20.0.1", "169.254.169.254", "100.100.1.1", "0.0.0.0",
            "224.0.0.1", "::1", "fe80::1", "fd00::1", "::ffff:192.168.1.1", "::ffff:8.8.8.8", "2002:c0a8:101::1", "64:ff9b::a00:1"]
        {
            assert!(!public(home.parse().unwrap()), "{home}");
        }
        for out in ["8.8.8.8", "172.32.0.1", "2606:4700::1111"] {
            assert!(public(out.parse().unwrap()), "{out}");
        }
        for bad in ["http://127.0.0.1/x", "https://[::1]/", "localhost", "https://me:pw@example.com", "example.com:8080",
            "https://apple.com@example.com/", "https://2130706433/", "https://0x7f.1/"]
        {
            assert!(address(bad).is_err(), "{bad}");
        }
        assert_eq!(address("http://example.com/a?b=c").unwrap().as_str(), "https://example.com/a?b=c");
        assert_eq!(address("www.example.com").unwrap().as_str(), "https://www.example.com/");
        assert!(!allowed(&Url::parse("http://example.com").unwrap()));
    }

    #[test]
    fn pages_describe_themselves() {
        let page = r#"<title>Plain</title><meta content='Tom &amp; Jerry&#39;s &#x1F600; > all' property="og:title">
            <meta name=description content="One
            two"><meta property="og:image" content="/a.png?x=1&amp;y=2"><script>alert(1)</script>"#;
        let (title, summary, image) = describe(page);
        assert_eq!(title.as_deref(), Some("Tom & Jerry's 😀 > all"));
        assert_eq!(summary.as_deref(), Some("One two"));
        assert_eq!(image.as_deref(), Some("/a.png?x=1&y=2"));
        assert_eq!(describe("<TITLE>\n Only this </TITLE>").0.as_deref(), Some("Only this"));
        assert_eq!(describe("nothing"), (None, None, None));
        assert_eq!(plain("a\u{202e}b &lt;b&gt; &unknown;"), "ab <b> &unknown;");
        assert_eq!(plain(&"é".repeat(500)).chars().count(), 241);
    }

    /// Goes out to the internet: cargo test link_fetch -- --ignored
    #[tokio::test]
    #[ignore]
    async fn a_real_page() {
        let dir = tempfile::tempdir().unwrap();
        let page = fetch("http://github.com/rust-lang/rust", dir.path()).await.unwrap();
        assert!(page.title.to_lowercase().contains("rust"), "{page:?}");
        let (file, w, h) = page.picture.expect("a picture");
        assert!(file.is_file() && w <= 600 && h <= 600);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "nothing else is left");
        // Public names for addresses at home.
        for home in ["https://localtest.me/", "https://127.0.0.1.nip.io/"] {
            assert!(fetch(home, dir.path()).await.is_err(), "{home}");
        }
    }
}
