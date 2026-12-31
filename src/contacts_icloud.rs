//! iCloud contacts: a one-way, incremental CardDAV sync with a local copy.
//!
//! The copy (`contacts-icloud.plist` and `contact-photos/` in the state
//! folder) is what the app reads, so names are there at once and offline. A
//! sync asks for the address book's change tag, then only for the cards that
//! changed, then for the pictures those cards point to.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use quick_xml::events::Event;
use reqwest::{Method, Url};
use serde::{Deserialize, Serialize};
use sha2::Digest;

use crate::contacts::ContactSource;
use crate::store::Contact;
use crate::vcard::{parse_vcard, photo_crop, photo_url};

const FILE: &str = "contacts-icloud.plist";
const PHOTOS: &str = "contact-photos";
/// A picture that couldn't be had is asked for again after this long.
const PHOTO_RETRY_SECS: u64 = 24 * 60 * 60;
const MAX_PHOTO_BYTES: usize = 10 * 1024 * 1024;

/// How to reach an account's contacts.
pub struct Account {
    pub dsid: String,
    pub token: String,
    /// The contacts server Apple named for this account.
    pub url: String,
    /// Device headers Apple expects along with the token.
    pub headers: HashMap<String, String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    dsid: String,
    #[serde(default)]
    tag: String,
    /// By address on the server.
    #[serde(default)]
    cards: BTreeMap<String, Card>,
    /// Picture address -> unix seconds of the last failed try.
    #[serde(default)]
    failed_photos: BTreeMap<String, u64>,
}

#[derive(Serialize, Deserialize)]
struct Card {
    etag: String,
    vcard: String,
}

fn load(dir: &Path) -> Saved {
    plist::from_file(dir.join(FILE)).unwrap_or_default()
}

fn save(dir: &Path, saved: &Saved) -> Result<()> {
    use crate::private_fs::Private;
    let tmp = dir.join(format!("{FILE}.partial"));
    let file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).private().open(&tmp)?;
    plist::to_writer_binary(std::io::BufWriter::new(file), saved)?;
    std::fs::rename(&tmp, dir.join(FILE))?;
    Ok(())
}

fn photo_path(dir: &Path, url: &str) -> PathBuf {
    let digest = sha2::Sha256::digest(url.as_bytes());
    let name: String = digest.iter().take(16).map(|b| format!("{b:02x}")).collect();
    dir.join(PHOTOS).join(name)
}

/// Forget the copy (on sign-out).
pub fn forget(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(FILE));
    let _ = std::fs::remove_dir_all(dir.join(PHOTOS));
}

/// The local copy as contacts. It never touches the network.
pub struct IcloudContactSource(pub PathBuf);

#[async_trait]
impl ContactSource for IcloudContactSource {
    async fn fetch_all(&self) -> Result<Vec<Contact>> {
        let dir = self.0.clone();
        tokio::task::spawn_blocking(move || {
            if !dir.join(FILE).is_file() {
                bail!("iCloud contacts have not been synced yet");
            }
            let saved = load(&dir);
            Ok(saved
                .cards
                .values()
                .filter_map(|card| {
                    let mut contact = parse_vcard(&card.vcard)?;
                    if contact.avatar.is_none() {
                        contact.avatar =
                            photo_url(&card.vcard).and_then(|u| std::fs::read(photo_path(&dir, &u)).ok());
                    }
                    if let Some(square) = contact
                        .avatar
                        .as_deref()
                        .and_then(|a| crate::image::contact_square(a, photo_crop(&card.vcard)))
                    {
                        contact.avatar = Some(square);
                    }
                    Some(contact)
                })
                .collect())
        })
        .await?
    }
}

/// What a sync did.
#[derive(Debug, Default, PartialEq)]
pub struct Outcome {
    pub cards: usize,
    pub changed: usize,
    pub removed: usize,
    pub photos: usize,
    pub photos_failed: usize,
}

impl Outcome {
    pub fn anything_new(&self) -> bool {
        self.changed + self.removed + self.photos > 0
    }
}

struct Dav {
    http: reqwest::Client,
    account: Account,
}

impl Dav {
    async fn send(&self, method: &str, url: &Url, depth: &str, body: String) -> Result<Vec<Response>> {
        if !is_icloud(url) {
            bail!("the contacts server pointed outside iCloud");
        }
        let mut request = self
            .http
            .request(Method::from_bytes(method.as_bytes())?, url.clone())
            .basic_auth(&self.account.dsid, Some(&self.account.token))
            .header("Depth", depth)
            .header("Content-Type", "text/xml; charset=utf-8");
        for (name, value) in &self.account.headers {
            request = request.header(name, value);
        }
        let response = request.body(body).send().await.map_err(|e| e.without_url())?;
        let status = response.status();
        if !status.is_success() {
            bail!("the contacts server answered {status} to {method}");
        }
        parse_multistatus(&response.text().await.map_err(|e| e.without_url())?)
    }

    async fn propfind(&self, url: &Url, depth: &str, props: &str) -> Result<Vec<Response>> {
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><d:propfind xmlns:d=\"DAV:\" \
             xmlns:c=\"urn:ietf:params:xml:ns:carddav\" xmlns:s=\"http://calendarserver.org/ns/\">\
             <d:prop>{props}</d:prop></d:propfind>"
        );
        self.send("PROPFIND", url, depth, body).await
    }

    /// The address of the account's address book.
    async fn address_book(&self) -> Result<(Url, String)> {
        let mut at = Url::parse(&self.account.url).context("contacts address")?;
        for (prop, name) in [
            ("<d:current-user-principal/>", "current-user-principal"),
            ("<c:addressbook-home-set/>", "addressbook-home-set"),
        ] {
            let found = self.propfind(&at, "0", prop).await?;
            let href = found
                .iter()
                .find_map(|r| r.props.get(name).map(|s| s.trim()).filter(|s| !s.is_empty()))
                .with_context(|| format!("the contacts server gave no {name}"))?;
            at = at.join(href)?;
        }
        let found = self.propfind(&at, "1", "<d:resourcetype/><s:getctag/><d:sync-token/>").await?;
        let kinds: Vec<&str> =
            found.iter().map(|r| r.props.get("resourcetype").map_or("", |t| t.trim())).collect();
        log::info!("iCloud contacts: the address book folder lists {kinds:?}");
        let named = found
            .into_iter()
            .find(|r| r.props.get("resourcetype").is_some_and(|t| t.split_whitespace().any(|t| t == "addressbook")));
        // Apple always calls the one address book "card", listed or not.
        let book = match named {
            Some(book) => book,
            None => Response { href: "card/".into(), ..Response::default() },
        };
        // "card/" must be added to the folder, not replace its last part.
        if !at.path().ends_with('/') {
            at.set_path(&format!("{}/", at.path()));
        }
        let tag = ["getctag", "sync-token"]
            .iter()
            .find_map(|p| book.props.get(*p).filter(|s| !s.trim().is_empty()).cloned())
            .unwrap_or_default();
        Ok((at.join(&book.href)?, tag))
    }

    async fn photo(&self, url: &str) -> Result<Vec<u8>> {
        let url = Url::parse(url)?;
        if !is_icloud(&url) {
            bail!("not an iCloud picture");
        }
        let mut request = self
            .http
            .get(url.clone())
            .basic_auth(&self.account.dsid, Some(&self.account.token));
        for (name, value) in &self.account.headers {
            request = request.header(name, value);
        }
        let mut response = request.send().await.map_err(|e| e.without_url())?;
        // The picture itself may live on a storage server, which must not
        // be sent the account's token.
        for _ in 0..3 {
            if !response.status().is_redirection() {
                break;
            }
            let to = response
                .headers()
                .get("location")
                .and_then(|l| l.to_str().ok())
                .and_then(|l| url.join(l).ok())
                .filter(|u| u.scheme() == "https")
                .context("redirect without an address")?;
            response = self.http.get(to).send().await.map_err(|e| e.without_url())?;
        }
        if !response.status().is_success() {
            bail!("status {}", response.status());
        }
        if response.content_length().is_some_and(|n| n > MAX_PHOTO_BYTES as u64) {
            bail!("picture too large");
        }
        let bytes = response.bytes().await.map_err(|e| e.without_url())?;
        if bytes.is_empty() || bytes.len() > MAX_PHOTO_BYTES {
            bail!("unusable picture");
        }
        Ok(bytes.to_vec())
    }
}

/// The account token goes to Apple's iCloud hosts over TLS and nowhere else.
fn is_icloud(url: &Url) -> bool {
    url.scheme() == "https" && url.host_str().is_some_and(|h| h == "icloud.com" || h.ends_with(".icloud.com"))
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Bring the copy in `dir` up to date.
pub async fn sync(dir: &Path, account: Account) -> Result<Outcome> {
    let dav = Dav {
        http: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(60))
            .build()?,
        account,
    };
    let mut saved = load(dir);
    if saved.dsid != dav.account.dsid {
        saved = Saved { dsid: dav.account.dsid.clone(), ..Saved::default() };
    }
    let mut outcome = Outcome::default();
    let (book, tag) = dav.address_book().await?;
    if tag.is_empty() || tag != saved.tag {
        let listed: BTreeMap<String, String> = dav
            .propfind(&book, "1", "<d:getetag/><d:resourcetype/>")
            .await?
            .into_iter()
            .filter(|r| !r.props.get("resourcetype").is_some_and(|t| t.contains("collection")))
            .filter_map(|r| Some((r.href, r.props.get("getetag")?.trim().to_string())))
            .collect();
        let before = saved.cards.len();
        saved.cards.retain(|href, _| listed.contains_key(href));
        outcome.removed = before - saved.cards.len();
        let wanted: Vec<&String> = listed
            .iter()
            .filter(|(href, etag)| saved.cards.get(*href).is_none_or(|c| c.etag != **etag))
            .map(|(href, _)| href)
            .collect();
        for chunk in wanted.chunks(100) {
            let hrefs: String = chunk
                .iter()
                .map(|h| format!("<d:href>{}</d:href>", quick_xml::escape::escape(h.as_str())))
                .collect();
            let body = format!(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?><c:addressbook-multiget xmlns:d=\"DAV:\" \
                 xmlns:c=\"urn:ietf:params:xml:ns:carddav\"><d:prop><d:getetag/><c:address-data/></d:prop>\
                 {hrefs}</c:addressbook-multiget>"
            );
            for mut r in dav.send("REPORT", &book, "1", body).await? {
                let (Some(etag), Some(vcard)) = (r.props.remove("getetag"), r.props.remove("address-data")) else {
                    continue;
                };
                saved.cards.insert(r.href, Card { etag: etag.trim().to_string(), vcard });
                outcome.changed += 1;
            }
        }
        // Only a complete copy may claim the tag; the rest is asked for again.
        saved.tag = if listed.keys().all(|h| saved.cards.contains_key(h)) { tag } else { String::new() };
        save(dir, &saved)?;
    }
    outcome.cards = saved.cards.len();
    sync_photos(dir, dav, &mut saved, &mut outcome).await?;
    Ok(outcome)
}

async fn sync_photos(dir: &Path, dav: Dav, saved: &mut Saved, outcome: &mut Outcome) -> Result<()> {
    use crate::private_fs::Private;
    let photos = dir.join(PHOTOS);
    std::fs::DirBuilder::new().recursive(true).private().create(&photos)?;
    let urls: HashSet<String> = saved.cards.values().filter_map(|c| photo_url(&c.vcard)).collect();
    saved.failed_photos.retain(|u, _| urls.contains(u));
    let keep: HashSet<PathBuf> = urls.iter().map(|u| photo_path(dir, u)).collect();
    for entry in std::fs::read_dir(&photos)?.flatten() {
        if !keep.contains(&entry.path()) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    let now = now();
    let missing: Vec<String> = urls
        .into_iter()
        .filter(|u| !photo_path(dir, u).is_file())
        .filter(|u| saved.failed_photos.get(u).is_none_or(|at| now.saturating_sub(*at) > PHOTO_RETRY_SECS))
        .collect();
    let dav = std::sync::Arc::new(dav);
    let mut reason = None;
    for chunk in missing.chunks(4) {
        let mut set = tokio::task::JoinSet::new();
        for url in chunk.iter().cloned() {
            let (dav, path) = (dav.clone(), photo_path(dir, &url));
            set.spawn(async move {
                let result = async {
                    let bytes = dav.photo(&url).await?;
                    let partial = path.with_extension("partial");
                    std::fs::write(&partial, bytes)?;
                    std::fs::rename(&partial, &path)?;
                    anyhow::Ok(())
                };
                let result = result.await;
                (url, result)
            });
        }
        while let Some(done) = set.join_next().await {
            let (url, result) = done?;
            match result {
                Ok(()) => {
                    saved.failed_photos.remove(&url);
                    outcome.photos += 1;
                }
                Err(e) => {
                    saved.failed_photos.insert(url, now);
                    outcome.photos_failed += 1;
                    reason = Some(e);
                }
            }
        }
    }
    if let Some(e) = reason {
        log::warn!("{} contact pictures could not be downloaded, for example: {e:#}", outcome.photos_failed);
    }
    if !missing.is_empty() {
        save(dir, saved)?;
    }
    Ok(())
}

#[derive(Debug, Default, PartialEq)]
struct Response {
    href: String,
    /// Property name (without namespace) -> its text. The names of empty
    /// elements inside `resourcetype` are its text.
    props: HashMap<String, String>,
}

fn parse_multistatus(xml: &str) -> Result<Vec<Response>> {
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut path: Vec<String> = Vec::new();
    let mut responses: Vec<Response> = Vec::new();
    let local = |name: quick_xml::name::LocalName| String::from_utf8_lossy(name.as_ref()).into_owned();
    // Text goes to the property it is inside of, or to the response's href.
    fn add(path: &[String], responses: &mut [Response], text: &str) {
        let Some(response) = responses.last_mut() else { return };
        match path.iter().position(|p| p == "prop") {
            Some(i) => {
                if let Some(prop) = path.get(i + 1) {
                    response.props.entry(prop.clone()).or_default().push_str(text);
                }
            }
            None if path.last().is_some_and(|p| p == "href") => response.href.push_str(text.trim()),
            None => {}
        }
    }
    loop {
        match reader.read_event()? {
            Event::Start(e) => {
                let name = local(e.local_name());
                if name == "response" {
                    responses.push(Response::default());
                }
                if path.last().is_some_and(|p| p == "resourcetype") {
                    add(&path, &mut responses, &format!(" {name}"));
                }
                path.push(name);
            }
            Event::Empty(e) => {
                if path.last().is_some_and(|p| p == "resourcetype") {
                    add(&path, &mut responses, &format!(" {}", local(e.local_name())));
                }
            }
            Event::End(_) => {
                path.pop();
            }
            Event::Text(t) => add(&path, &mut responses, &t.decode()?),
            Event::CData(t) => add(&path, &mut responses, &t.decode()?),
            Event::GeneralRef(r) => {
                let text = match r.resolve_char_ref()? {
                    Some(c) => c.to_string(),
                    None => match &*r.decode()? {
                        "amp" => "&".into(),
                        "lt" => "<".into(),
                        "gt" => ">".into(),
                        "quot" => "\"".into(),
                        "apos" => "'".into(),
                        _ => String::new(),
                    },
                };
                add(&path, &mut responses, &text);
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(responses)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_an_address_book_listing() {
        let xml = r#"<?xml version="1.0"?><multistatus xmlns="DAV:"><response>
            <href>/1/carddavhome/card/</href><propstat><prop><resourcetype><collection/>
            <addressbook xmlns="urn:ietf:params:xml:ns:carddav"/></resourcetype>
            <getctag xmlns="http://calendarserver.org/ns/">T1</getctag></prop></propstat></response>
            <response><href>/1/carddavhome/card/a.vcf</href><propstat><prop><getetag>"e&quot;1"</getetag>
            <C:address-data xmlns:C="urn:ietf:params:xml:ns:carddav">BEGIN:VCARD&#13;
FN:A &amp; B&#13;
END:VCARD</C:address-data></prop></propstat></response></multistatus>"#;
        let r = parse_multistatus(xml).unwrap();
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].href, "/1/carddavhome/card/");
        assert!(r[0].props["resourcetype"].split(' ').any(|t| t == "addressbook"));
        assert_eq!(r[0].props["getctag"], "T1");
        assert_eq!(r[1].props["getetag"], "\"e\"1\"");
        assert_eq!(r[1].props["address-data"], "BEGIN:VCARD\r\nFN:A & B\r\nEND:VCARD");
    }

    #[test]
    fn a_nested_href_belongs_to_its_property() {
        let xml = r#"<d:multistatus xmlns:d="DAV:"><d:response><d:href>/</d:href><d:propstat><d:prop>
            <d:current-user-principal><d:href>/1/principal/</d:href></d:current-user-principal>
            </d:prop></d:propstat></d:response></d:multistatus>"#;
        let r = parse_multistatus(xml).unwrap();
        assert_eq!(r[0].href, "/");
        assert_eq!(r[0].props["current-user-principal"].trim(), "/1/principal/");
    }

    #[test]
    fn the_token_only_goes_to_icloud() {
        let ok = |u: &str| is_icloud(&Url::parse(u).unwrap());
        assert!(ok("https://p1-contacts.icloud.com:443/"));
        assert!(!ok("http://p1-contacts.icloud.com/"));
        assert!(!ok("https://icloud.com.example.org/"));
        assert!(!ok("https://noticloud.com/"));
    }

    #[tokio::test]
    async fn the_copy_reads_back_with_its_pictures() {
        let dir = tempfile::tempdir().unwrap();
        let url = "https://gateway.icloud.com/contacts/x/ck/card/abc";
        let vcard = format!("BEGIN:VCARD\r\nUID:1\r\nFN:Ann\r\nPHOTO;VALUE=uri:{url}\r\nEND:VCARD\r\n");
        let chosen = vcard.replace("PHOTO;", "PHOTO;X-ABCROP-RECTANGLE=ABClipRect_1&22&390&239&238&ab==;");
        assert_eq!(photo_crop(&chosen), Some((22, 390, 239, 238)));
        assert_eq!(photo_url(&chosen).as_deref(), Some(url));
        assert_eq!(photo_crop(&vcard), None);
        assert!(IcloudContactSource(dir.path().into()).fetch_all().await.is_err(), "not synced yet");
        let mut saved = Saved::default();
        saved.cards.insert("/a.vcf".into(), Card { etag: "1".into(), vcard });
        save(dir.path(), &saved).unwrap();
        std::fs::create_dir(dir.path().join(PHOTOS)).unwrap();
        std::fs::write(photo_path(dir.path(), url), b"picture").unwrap();
        let got = IcloudContactSource(dir.path().into()).fetch_all().await.unwrap();
        assert_eq!(got[0].display_name, "Ann");
        assert_eq!(got[0].avatar.as_deref(), Some(&b"picture"[..]));
        forget(dir.path());
        assert!(!dir.path().join(FILE).exists());
    }
}
