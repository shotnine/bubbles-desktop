//! Search and the per-chat media lists (photos, links, files).

use super::*;

/// Full-text index over message text, kept current by triggers. Only the
/// index is stored; the text itself stays in `message`.
pub(super) const DDL_V13: &str = "
ALTER TABLE attachment ADD COLUMN cloud_record TEXT;
CREATE INDEX idx_attachment_guid ON attachment(guid);
CREATE TABLE cloud_attachment(
  guid        TEXT PRIMARY KEY,
  record_id   TEXT NOT NULL,
  mime_type   TEXT,
  name        TEXT,
  total_bytes INTEGER
);
CREATE INDEX idx_cloud_attachment_record ON cloud_attachment(record_id);
CREATE VIRTUAL TABLE message_fts USING fts5(
  text, content='message', content_rowid='id',
  tokenize='unicode61 remove_diacritics 2', prefix='2 3'
);
INSERT INTO message_fts(rowid, text) SELECT id, text FROM message WHERE text IS NOT NULL;
CREATE TRIGGER message_fts_insert AFTER INSERT ON message WHEN new.text IS NOT NULL BEGIN
  INSERT INTO message_fts(rowid, text) VALUES (new.id, new.text);
END;
CREATE TRIGGER message_fts_delete AFTER DELETE ON message WHEN old.text IS NOT NULL BEGIN
  INSERT INTO message_fts(message_fts, rowid, text) VALUES ('delete', old.id, old.text);
END;
CREATE TRIGGER message_fts_update AFTER UPDATE OF text ON message WHEN old.text IS NOT new.text BEGIN
  INSERT INTO message_fts(message_fts, rowid, text)
    SELECT 'delete', old.id, old.text WHERE old.text IS NOT NULL;
  INSERT INTO message_fts(rowid, text) SELECT new.id, new.text WHERE new.text IS NOT NULL;
END;
";

/// What is said in voice messages and videos, by the attachment's guid. It
/// goes when the message does.
pub(super) const DDL_V17: &str = "
CREATE TABLE transcript(guid TEXT PRIMARY KEY, srt TEXT NOT NULL);
CREATE VIRTUAL TABLE transcript_fts USING fts5(
  guid UNINDEXED, text, tokenize='unicode61 remove_diacritics 2', prefix='2 3'
);
CREATE TRIGGER transcript_gone AFTER DELETE ON attachment WHEN old.guid IS NOT NULL
  AND NOT EXISTS (SELECT 1 FROM attachment WHERE guid = old.guid) BEGIN
  DELETE FROM transcript_fts WHERE guid = old.guid AND EXISTS (SELECT 1 FROM transcript WHERE guid = old.guid);
  DELETE FROM transcript WHERE guid = old.guid;
END;
";

pub fn set_transcript(c: &mut Connection, guid: &str, said: &[Segment]) -> rusqlite::Result<()> {
    let tx = c.transaction()?;
    tx.execute("INSERT OR REPLACE INTO transcript(guid, srt) VALUES (?1, ?2)", params![guid, Segment::to_srt(said)])?;
    tx.execute("DELETE FROM transcript_fts WHERE guid = ?1", params![guid])?;
    tx.execute("INSERT INTO transcript_fts(guid, text) VALUES (?1, ?2)", params![guid, Segment::whole(said)])?;
    tx.commit()
}

/// What iCloud knows about one attachment. The file itself stays there until
/// someone looks at it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CloudAttachmentMeta {
    pub guid: String,
    pub record_id: String,
    pub mime: Option<String>,
    pub name: Option<String>,
    pub total_bytes: Option<i64>,
}

/// A message found by search.
#[derive(Clone, Debug)]
pub struct MessageHit {
    pub guid: String,
    pub chat_id: i64,
    pub sender: Option<String>,
    pub is_from_me: bool,
    pub text: String,
    pub date: i64,
}

/// A photo, video or file, with the message it came in.
#[derive(Clone, Debug)]
pub struct MediaHit {
    pub message_guid: String,
    pub chat_id: i64,
    pub date: i64,
    pub attachment: StoredAttachment,
}

/// A web link, with the message it came in.
#[derive(Clone, Debug, PartialEq)]
pub struct LinkHit {
    pub message_guid: String,
    pub chat_id: i64,
    pub date: i64,
    pub url: String,
    pub title: Option<String>,
    pub image_path: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct SearchResults {
    pub messages: Vec<MessageHit>,
    /// Photos and videos.
    pub media: Vec<MediaHit>,
    pub links: Vec<LinkHit>,
    pub files: Vec<MediaHit>,
}

/// The words someone typed as an FTS5 query: every word must appear, and each
/// may be the start of a longer one. `None` when there is nothing to look for.
fn fts_query(typed: &str) -> Option<String> {
    let words: Vec<String> = typed
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| format!("\"{w}\"*"))
        .collect();
    (!words.is_empty()).then(|| words.join(" "))
}

/// `typed` as a LIKE pattern matching anywhere, its own wildcards escaped.
fn like_pattern(typed: &str) -> String {
    let escaped = typed.trim().replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
    format!("%{escaped}%")
}

static URL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r#"(?i)https?://[^\s<>"\u{fffc}]+"#).unwrap()
});

/// The web links in a message, without the punctuation that ends a sentence.
pub fn urls_in(text: &str) -> Vec<String> {
    let mut urls: Vec<String> = Vec::new();
    for m in URL.find_iter(text) {
        let mut url = m.as_str().trim_end_matches(['.', ',', ';', ':', '!', '?', '\'', '’', '”']);
        // "(see https://example.com)": the bracket belongs to the sentence.
        while url.ends_with(')') && url.matches(')').count() > url.matches('(').count() {
            url = &url[..url.len() - 1];
        }
        if !urls.iter().any(|u| u == url) {
            urls.push(url.to_string());
        }
    }
    urls
}

const ATT_COLS: &str = "m.guid, m.chat_id, m.date, a.mime_type, a.transfer_name, a.local_path, \
     a.is_sticker, a.is_live_photo, a.pairing_id, a.width, a.height, a.guid, a.cloud_record, a.total_bytes, \
     (SELECT srt FROM transcript WHERE guid = a.guid)";

fn media_row(r: &rusqlite::Row) -> rusqlite::Result<MediaHit> {
    Ok(MediaHit {
        message_guid: r.get(0)?,
        chat_id: r.get(1)?,
        date: r.get(2)?,
        attachment: StoredAttachment {
            mime: r.get(3)?,
            name: r.get(4)?,
            local_path: r.get(5)?,
            is_sticker: r.get::<_, i64>(6)? != 0,
            is_live_photo: r.get::<_, i64>(7)? != 0,
            pairing_id: r.get(8)?,
            width: r.get(9)?,
            height: r.get(10)?,
            guid: r.get(11)?,
            cloud_record: r.get(12)?,
            total_bytes: r.get(13)?,
            transcript: r.get::<_, Option<String>>(14)?.map(|s| Segment::from_srt(&s)),
        },
    })
}

/// Photos and videos, or everything else. A Live Photo is listed once, by its
/// still; stickers and files that can't be had any more are left out.
fn kind_filter(visual: bool) -> &'static str {
    if visual {
        "(a.mime_type LIKE 'image/%' OR a.mime_type LIKE 'video/%')
         AND a.is_sticker = 0
         AND NOT (a.is_live_photo = 1 AND a.mime_type LIKE 'video/%')
         AND (a.local_path IS NOT NULL OR a.cloud_record IS NOT NULL)"
    } else {
        "COALESCE(a.mime_type, '') NOT LIKE 'image/%'
         AND COALESCE(a.mime_type, '') NOT LIKE 'video/%'
         AND a.transfer_name IS NOT NULL
         AND (a.local_path IS NOT NULL OR a.cloud_record IS NOT NULL)"
    }
}

pub fn chat_media(c: &Connection, chat_id: i64, visual: bool, limit: i64) -> rusqlite::Result<Vec<MediaHit>> {
    let mut stmt = c.prepare(&format!(
        "SELECT {ATT_COLS} FROM message m JOIN attachment a ON a.message_id = m.id
         WHERE m.chat_id = ?1 AND {} ORDER BY m.date DESC, a.id LIMIT ?2",
        kind_filter(visual)
    ))?;
    let rows = stmt.query_map(params![chat_id, limit], media_row)?;
    rows.collect()
}

fn links_where(
    c: &Connection,
    condition: &str,
    args: &[&dyn rusqlite::ToSql],
    keep: impl Fn(&LinkHit) -> bool,
    limit: usize,
) -> rusqlite::Result<Vec<LinkHit>> {
    let mut stmt = c.prepare(&format!(
        "SELECT m.guid, m.chat_id, m.date, m.text, p.title, p.image_path
         FROM message m
         LEFT JOIN message_link_preview p ON p.message_guid = m.guid AND p.part_idx = 0
         WHERE m.text LIKE '%http%://%' AND {condition} ORDER BY m.date DESC, m.id DESC"
    ))?;
    let mut rows = stmt.query(args)?;
    let mut hits = Vec::new();
    while let Some(r) = rows.next()? {
        let text: String = r.get(3)?;
        for (i, url) in urls_in(&text).into_iter().enumerate() {
            // The preview belongs to the first link.
            let hit = LinkHit {
                message_guid: r.get(0)?,
                chat_id: r.get(1)?,
                date: r.get(2)?,
                url,
                title: if i == 0 { r.get(4)? } else { None },
                image_path: if i == 0 { r.get(5)? } else { None },
            };
            if keep(&hit) {
                hits.push(hit);
            }
        }
        if hits.len() >= limit {
            break;
        }
    }
    hits.truncate(limit);
    Ok(hits)
}

pub fn chat_links(c: &Connection, chat_id: i64, limit: usize) -> rusqlite::Result<Vec<LinkHit>> {
    links_where(c, "m.chat_id = ?1", &[&chat_id], |_| true, limit)
}

/// Search everything. `people` are the chats whose title matches what was
/// typed: their photos, links and files count as matches too, so a name finds
/// what that person sent.
/// Nothing of hidden chats is found unless `with_hidden`.
pub fn search(c: &Connection, typed: &str, people: &[i64], with_hidden: bool) -> rusqlite::Result<SearchResults> {
    let open = if with_hidden { "1" } else { "m.chat_id NOT IN (SELECT id FROM chat WHERE hidden)" };
    let mut found = SearchResults::default();
    let like = like_pattern(typed);
    let chats = people.iter().map(|id| id.to_string()).collect::<Vec<_>>().join(",");
    let fts = fts_query(typed);
    if let Some(q) = &fts {
        let mut stmt = c.prepare(&format!(
            "SELECT m.guid, m.chat_id, h.address, m.is_from_me, m.text, m.date
             FROM message m LEFT JOIN handle h ON h.id = m.sender_handle_id
             WHERE m.id IN (SELECT rowid FROM message_fts WHERE message_fts MATCH ?1)
               AND m.associated_guid IS NULL AND {open}
             ORDER BY m.date DESC LIMIT 100"
        ))?;
        let rows = stmt.query_map(params![q], |r| {
            Ok(MessageHit {
                guid: r.get(0)?,
                chat_id: r.get(1)?,
                sender: r.get(2)?,
                is_from_me: r.get::<_, i64>(3)? != 0,
                text: r.get(4)?,
                date: r.get(5)?,
            })
        })?;
        found.messages = rows.collect::<rusqlite::Result<_>>()?;
        // What was said in voice messages and videos counts too.
        let mut stmt = c.prepare(&format!(
            "SELECT m.guid, m.chat_id, h.address, m.is_from_me, t.text, m.date
             FROM transcript_fts t JOIN attachment a ON a.guid = t.guid JOIN message m ON m.id = a.message_id
             LEFT JOIN handle h ON h.id = m.sender_handle_id
             WHERE transcript_fts MATCH ?1 AND {open} ORDER BY m.date DESC LIMIT 100"
        ))?;
        let spoken = stmt.query_map(params![q], |r| {
            Ok(MessageHit {
                guid: r.get(0)?,
                chat_id: r.get(1)?,
                sender: r.get(2)?,
                is_from_me: r.get::<_, i64>(3)? != 0,
                text: r.get(4)?,
                date: r.get(5)?,
            })
        })?;
        for hit in spoken {
            let hit = hit?;
            if !found.messages.iter().any(|m| m.guid == hit.guid) {
                found.messages.push(hit);
            }
        }
        found.messages.sort_by_key(|m| std::cmp::Reverse(m.date));
        found.messages.truncate(100);
    }
    if typed.trim().is_empty() {
        return Ok(found);
    }
    // No words (only punctuation, an emoji) match no text, so nothing here.
    let q = fts.unwrap_or_else(|| "\"\"".into());
    for visual in [true, false] {
        let mut stmt = c.prepare(&format!(
            "SELECT {ATT_COLS} FROM attachment a JOIN message m ON m.id = a.message_id
             WHERE {} AND {open} AND (a.transfer_name LIKE ?1 ESCAPE '\\' OR m.chat_id IN ({chats})
                OR m.id IN (SELECT rowid FROM message_fts WHERE message_fts MATCH ?2))
             ORDER BY m.date DESC LIMIT 60",
            kind_filter(visual)
        ))?;
        let hits = stmt.query_map(params![like, q], media_row)?.collect::<rusqlite::Result<_>>()?;
        if visual {
            found.media = hits;
        } else {
            found.files = hits;
        }
    }
    let needle = typed.trim().to_lowercase();
    let words_found: std::collections::HashSet<&str> =
        found.messages.iter().map(|m| m.guid.as_str()).collect();
    found.links = links_where(
        c,
        &format!(
            "{open} AND (m.text LIKE ?1 ESCAPE '\\' OR p.title LIKE ?1 ESCAPE '\\' OR m.chat_id IN ({chats})
              OR m.id IN (SELECT rowid FROM message_fts WHERE message_fts MATCH ?2))"
        ),
        &[&like, &q],
        |hit| {
            people.contains(&hit.chat_id)
                || words_found.contains(hit.message_guid.as_str())
                || hit.url.to_lowercase().contains(&needle)
                || hit.title.as_ref().is_some_and(|t| t.to_lowercase().contains(&needle))
        },
        60,
    )?;
    Ok(found)
}

/// Messages around `(date, guid)`: up to `before` older ones and `after`
/// newer ones, oldest first. The flag says whether newer ones were left out.
pub fn messages_around(
    c: &Connection,
    chat_id: i64,
    guid: &str,
    before: i64,
    after: i64,
) -> rusqlite::Result<Option<(Vec<StoredMessage>, bool)>> {
    let at: Option<(i64, i64)> = c
        .query_row(
            "SELECT date, id FROM message WHERE guid = ?1 AND chat_id = ?2",
            params![guid, chat_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((date, id)) = at else { return Ok(None) };
    let mut messages = query_messages_page(c, chat_id, Some((date, id)), before)?;
    let mut stmt = c.prepare(&format!(
        "SELECT {MSG_COLS} FROM message m LEFT JOIN handle h ON h.id = m.sender_handle_id
         WHERE m.chat_id = ?1 AND (m.date > ?2 OR (m.date = ?2 AND m.id >= ?3))
         ORDER BY m.date ASC, m.id ASC LIMIT ?4"
    ))?;
    let mut newer = stmt
        .query_map(params![chat_id, date, id, after + 1], map_message_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let more = newer.len() as i64 > after;
    newer.truncate(after as usize);
    attach_to(c, &mut newer)?;
    messages.extend(newer);
    Ok(Some((messages, more)))
}

/// The first message from `from` until `to`, or if there is none the one
/// closest to that time.
pub fn message_near(c: &Connection, chat_id: i64, from: i64, to: i64) -> rusqlite::Result<Option<String>> {
    let one = |compare: &str, order: &str| {
        c.query_row(
            &format!(
                "SELECT guid, date FROM message
                 WHERE chat_id = ?1 AND associated_guid IS NULL AND item_type = 0 AND date {compare} ?2
                 ORDER BY date {order}, id {order} LIMIT 1"
            ),
            params![chat_id, from],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        )
        .optional()
    };
    let after = one(">=", "ASC")?;
    if after.as_ref().is_some_and(|(_, date)| *date < to) {
        return Ok(after.map(|(guid, _)| guid));
    }
    let nearest = match (one("<", "DESC")?, after) {
        (Some(b), Some(a)) => Some(if from - b.1 <= a.1 - to { b } else { a }),
        (b, a) => b.or(a),
    };
    Ok(nearest.map(|(guid, _)| guid))
}

/// The days of the month, 1 to 31, that have messages between two moments of
/// the same month.
pub fn days_with_messages(c: &Connection, chat_id: i64, from: i64, to: i64) -> rusqlite::Result<Vec<u32>> {
    c.prepare(
        "SELECT DISTINCT CAST(strftime('%d', date / 1000, 'unixepoch', 'localtime') AS INTEGER) FROM message
         WHERE chat_id = ?1 AND associated_guid IS NULL AND item_type = 0 AND date >= ?2 AND date < ?3",
    )?
    .query_map(params![chat_id, from, to], |r| r.get(0))?
    .collect()
}

/// The last of the `limit` messages that follow `after`, a date and id. None
/// if there aren't more than that.
pub fn page_end(c: &Connection, chat_id: i64, after: (i64, i64), limit: i64) -> rusqlite::Result<Option<(i64, i64)>> {
    let next: Vec<(i64, i64)> = c
        .prepare(
            "SELECT date, id FROM message WHERE chat_id = ?1 AND (date > ?2 OR (date = ?2 AND id > ?3))
             ORDER BY date, id LIMIT ?4",
        )?
        .query_map(params![chat_id, after.0, after.1, limit + 1], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(if next.len() as i64 > limit { next.get(limit as usize - 1).copied() } else { None })
}

/// Record what iCloud knows about attachments, and give the ones already in a
/// message their name, type and where to download them.
pub fn put_cloud_attachments(c: &mut Connection, metas: &[CloudAttachmentMeta]) -> rusqlite::Result<()> {
    let tx = c.transaction()?;
    {
        let mut put = tx.prepare(
            "INSERT INTO cloud_attachment(guid, record_id, mime_type, name, total_bytes)
             VALUES (?1,?2,?3,?4,?5)
             ON CONFLICT(guid) DO UPDATE SET record_id = excluded.record_id,
               mime_type = excluded.mime_type, name = excluded.name, total_bytes = excluded.total_bytes",
        )?;
        let mut link = tx.prepare(
            "UPDATE attachment SET cloud_record = ?2, mime_type = COALESCE(mime_type, ?3),
                    transfer_name = COALESCE(transfer_name, ?4), total_bytes = COALESCE(total_bytes, ?5)
             WHERE guid = ?1",
        )?;
        for m in metas {
            let row = params![m.guid, m.record_id, m.mime, m.name, m.total_bytes];
            put.execute(row)?;
            link.execute(row)?;
        }
    }
    tx.commit()
}

/// Attachments deleted from iCloud can no longer be downloaded.
pub fn drop_cloud_attachments(c: &mut Connection, record_ids: &[String]) -> rusqlite::Result<()> {
    let tx = c.transaction()?;
    for id in record_ids {
        tx.execute(
            "UPDATE attachment SET cloud_record = NULL
             WHERE guid IN (SELECT guid FROM cloud_attachment WHERE record_id = ?1)",
            params![id],
        )?;
        tx.execute("DELETE FROM cloud_attachment WHERE record_id = ?1", params![id])?;
    }
    tx.commit()
}

/// Fill in one just-stored attachment from what iCloud already told us.
pub(super) fn link_cloud_attachment(c: &Connection, guid: &str) -> rusqlite::Result<()> {
    c.execute(
        "UPDATE attachment SET
            cloud_record  = ca.record_id,
            mime_type     = COALESCE(attachment.mime_type, ca.mime_type),
            transfer_name = COALESCE(attachment.transfer_name, ca.name),
            total_bytes   = COALESCE(attachment.total_bytes, ca.total_bytes)
         FROM cloud_attachment ca WHERE ca.guid = attachment.guid AND attachment.guid = ?1",
        params![guid],
    )?;
    Ok(())
}

impl Store {
    pub async fn search(&self, typed: String, people: Vec<i64>, with_hidden: bool) -> Result<SearchResults> {
        Ok(self.conn.call(move |c| Ok(search(c, &typed, &people, with_hidden)?)).await?)
    }

    /// Photos and videos, links, and files of one chat, newest first.
    pub async fn chat_library(&self, chat_id: i64) -> Result<(Vec<MediaHit>, Vec<LinkHit>, Vec<MediaHit>)> {
        Ok(self
            .conn
            .call(move |c| {
                Ok((
                    chat_media(c, chat_id, true, 600)?,
                    chat_links(c, chat_id, 300)?,
                    chat_media(c, chat_id, false, 300)?,
                ))
            })
            .await?)
    }

    pub async fn messages_around(
        &self,
        chat_id: i64,
        guid: String,
        before: i64,
        after: i64,
    ) -> Result<Option<(Vec<StoredMessage>, bool)>> {
        Ok(self
            .conn
            .call(move |c| Ok(messages_around(c, chat_id, &guid, before, after)?))
            .await?)
    }

    pub async fn message_near(&self, chat_id: i64, from: i64, to: i64) -> Result<Option<String>> {
        Ok(self.conn.call(move |c| Ok(message_near(c, chat_id, from, to)?)).await?)
    }

    pub async fn days_with_messages(&self, chat_id: i64, from: i64, to: i64) -> Result<Vec<u32>> {
        Ok(self.conn.call(move |c| Ok(days_with_messages(c, chat_id, from, to)?)).await?)
    }

    pub async fn page_end(&self, chat_id: i64, after: (i64, i64), limit: i64) -> Result<Option<(i64, i64)>> {
        Ok(self.conn.call(move |c| Ok(page_end(c, chat_id, after, limit)?)).await?)
    }

    pub async fn put_cloud_attachments(&self, metas: Vec<CloudAttachmentMeta>, deleted: Vec<String>) -> Result<()> {
        Ok(self
            .conn
            .call(move |c| {
                put_cloud_attachments(c, &metas)?;
                Ok(drop_cloud_attachments(c, &deleted)?)
            })
            .await?)
    }

    /// The iCloud file of a sticker used as a reaction, once it's known.
    pub async fn cloud_sticker(&self, guid: String) -> Result<Option<StoredAttachment>> {
        Ok(self
            .conn
            .call(move |c| {
                Ok(c.query_row(
                    "SELECT record_id, mime_type, name, total_bytes FROM cloud_attachment WHERE guid = ?1",
                    params![guid],
                    |r| {
                        Ok(StoredAttachment {
                            guid: Some(guid.clone()),
                            cloud_record: r.get(0)?,
                            mime: r.get(1)?,
                            name: r.get(2)?,
                            total_bytes: r.get(3)?,
                            ..Default::default()
                        })
                    },
                )
                .optional()?)
            })
            .await?)
    }

    /// Forget a reaction of mine that couldn't be sent.
    pub async fn remove_reaction(&self, guid: String) -> Result<()> {
        self.conn
            .call(move |c| {
                c.execute("DELETE FROM message WHERE guid = ?1 AND associated_guid IS NOT NULL", params![guid])?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// The sticker known as `from` has been saved at `path`.
    pub async fn set_sticker_path(&self, from: String, path: String) -> Result<()> {
        self.conn
            .call(move |c| {
                c.execute(
                    "UPDATE message SET reaction_detail = ?2
                     WHERE associated_guid IS NOT NULL AND reaction_detail = ?1",
                    params![from, path],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// The file behind an iCloud attachment has been saved at `path`.
    pub async fn set_attachment_path(&self, guid: String, path: String) -> Result<()> {
        self.conn
            .call(move |c| {
                c.execute(
                    "UPDATE attachment SET local_path = ?2, width = NULL, height = NULL WHERE guid = ?1",
                    params![guid, path],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        migrate(&c).unwrap();
        c
    }

    fn put(c: &mut Connection, guid: &str, who: &str, text: &str, date: i64, atts: &[&str]) {
        let attachments = atts
            .iter()
            .map(|g| AttachmentRecord { guid: Some(g.to_string()), ..Default::default() })
            .collect();
        apply_blocking(
            c,
            Ingest::Message(IncomingMessage {
                guid: guid.into(),
                chat: ChatRef { participants: vec![who.into()], ..Default::default() },
                sender: Some(who.into()),
                text: Some(text.into()),
                date,
                attachments,
                ..Default::default()
            }),
        )
        .unwrap();
    }

    fn found(c: &Connection, typed: &str) -> Vec<String> {
        search(c, typed, &[], false).unwrap().messages.into_iter().map(|m| m.guid).collect()
    }

    fn meta(guid: &str, mime: &str, name: &str) -> CloudAttachmentMeta {
        CloudAttachmentMeta {
            guid: guid.into(),
            record_id: format!("rec-{guid}"),
            mime: Some(mime.into()),
            name: Some(name.into()),
            total_bytes: Some(10),
        }
    }

    #[test]
    fn finds_words_by_their_start_whatever_the_accents() {
        let mut c = db();
        put(&mut c, "A", "tel:+1", "Meet at the Café tomorrow", 1, &[]);
        put(&mut c, "B", "tel:+1", "tomorrow is fine", 2, &[]);
        assert_eq!(found(&c, "tomor"), ["B", "A"], "newest first");
        assert_eq!(found(&c, "cafe tom"), ["A"], "every word must match");
        assert!(found(&c, "\"*").is_empty(), "punctuation is not a query");
        assert!(found(&c, "").is_empty());
    }

    #[test]
    fn the_index_follows_edits_and_deletions() {
        let mut c = db();
        put(&mut c, "A", "tel:+1", "banana", 1, &[]);
        put(&mut c, "A", "tel:+1", "cherry", 1, &[]);
        assert!(found(&c, "banana").is_empty());
        assert_eq!(found(&c, "cherry"), ["A"]);
        c.execute("DELETE FROM chat", []).unwrap();
        assert!(found(&c, "cherry").is_empty());
        c.execute("INSERT INTO message_fts(message_fts) VALUES('integrity-check')", []).unwrap();
    }

    #[test]
    fn links_lose_the_punctuation_around_them() {
        assert_eq!(
            urls_in("see (https://a.example/x), HTTPS://b.example/y_(z)! and https://a.example/x."),
            ["https://a.example/x", "HTTPS://b.example/y_(z)"]
        );
        assert!(urls_in("no links").is_empty());
    }

    #[test]
    fn lists_and_finds_links() {
        let mut c = db();
        put(&mut c, "A", "tel:+1", "look https://shop.example/50%off", 1, &[]);
        put(&mut c, "B", "tel:+2", "nothing here", 2, &[]);
        assert_eq!(chat_links(&c, 1, 10).unwrap()[0].url, "https://shop.example/50%off");
        assert_eq!(search(&c, "shop.ex", &[], false).unwrap().links.len(), 1);
        assert_eq!(search(&c, "0%o", &[], false).unwrap().links.len(), 1);
        assert_eq!(search(&c, "zzz", &[1], false).unwrap().links.len(), 1, "a person's links");
        assert!(search(&c, "zzz", &[], false).unwrap().links.is_empty());
    }

    #[test]
    fn hidden_chats_are_not_found() {
        let mut c = db();
        put_cloud_attachments(&mut c, &[meta("a1", "image/png", "plan.png"), meta("a2", "application/pdf", "plan.pdf")])
            .unwrap();
        put(&mut c, "A", "tel:+1", "the plan https://plan.example", 1, &["a1", "a2"]);
        put(&mut c, "B", "tel:+2", "another plan", 2, &[]);
        let said = [Segment { from_ms: 0, to_ms: 9, text: "secret plan".into() }];
        set_transcript(&mut c, "a1", &said).unwrap();
        let count = |c: &Connection, with_hidden| {
            let f = search(c, "plan", &[1], with_hidden).unwrap();
            (f.messages.len(), f.media.len(), f.links.len(), f.files.len())
        };
        assert_eq!(count(&c, false), (2, 1, 1, 1));
        c.execute("UPDATE chat SET hidden = 1 WHERE id = 1", []).unwrap();
        assert_eq!(count(&c, false), (1, 0, 0, 0));
        assert_eq!(count(&c, true), (2, 1, 1, 1));
        assert!(search(&c, "secret", &[], false).unwrap().messages.is_empty());
    }

    #[test]
    fn attachments_meet_their_details_in_either_order() {
        let mut c = db();
        put_cloud_attachments(&mut c, &[meta("att-1", "image/heic", "IMG_1.HEIC")]).unwrap();
        put(&mut c, "A", "tel:+1", "\u{fffc}", 1, &["att-1"]);
        put(&mut c, "B", "tel:+1", "\u{fffc}", 2, &["att-2"]);
        assert_eq!(chat_media(&c, 1, true, 10).unwrap().len(), 1, "unknown ones are not listed");
        put_cloud_attachments(&mut c, &[meta("att-2", "application/pdf", "Lease.pdf")]).unwrap();
        let files = search(&c, "lease", &[], false).unwrap().files;
        assert_eq!(files[0].attachment.cloud_record.as_deref(), Some("rec-att-2"));
        assert_eq!(files[0].message_guid, "B");
        drop_cloud_attachments(&mut c, &["rec-att-2".into()]).unwrap();
        assert!(chat_media(&c, 1, false, 10).unwrap().is_empty());
    }

    #[test]
    fn a_rescan_adds_attachments_to_a_stored_message_once() {
        let mut c = db();
        put(&mut c, "A", "tel:+1", "\u{fffc}", 1, &[]);
        put(&mut c, "A", "tel:+1", "\u{fffc}", 1, &["att-1"]);
        put(&mut c, "A", "tel:+1", "\u{fffc}", 1, &["att-1"]);
        let n: i64 = c.query_row("SELECT COUNT(*) FROM attachment", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn spoken_words_are_found_until_the_message_goes() {
        let mut c = db();
        put(&mut c, "A", "tel:+1", "\u{fffc}", 1, &["att-1"]);
        let said = Segment::from_srt("1\n00:00:00,290 --> 00:01:08,000\n Meet at the\n harbour\n\n2\n00:01:08,000 --> 01:00:10,530\n at nine\n");
        assert_eq!(said[1], Segment { from_ms: 68_000, to_ms: 3_610_530, text: "at nine".into() });
        assert_eq!(Segment::from_srt(&Segment::to_srt(&said)), said);
        assert!(search(&c, "harbour", &[], false).unwrap().messages.is_empty());
        set_transcript(&mut c, "att-1", &said).unwrap();
        set_transcript(&mut c, "att-1", &said).unwrap();
        let hits = search(&c, "harb nine", &[], false).unwrap().messages;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].text, "Meet at the harbour at nine");
        let m = &messages_around(&c, 1, "A", 1, 1).unwrap().unwrap().0[0];
        assert_eq!(m.attachments[0].transcript.as_ref(), Some(&said));
        delete_chats_blocking(&mut c, &[1]).unwrap();
        let left: i64 = c.query_row("SELECT (SELECT COUNT(*) FROM transcript) + (SELECT COUNT(*) FROM transcript_fts)", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn a_window_around_a_message() {
        let mut c = db();
        for i in 0..10 {
            put(&mut c, &format!("M{i}"), "tel:+1", "x", i, &[]);
        }
        let (msgs, more) = messages_around(&c, 1, "M5", 2, 3).unwrap().unwrap();
        let guids: Vec<_> = msgs.iter().map(|m| m.guid.as_str()).collect();
        assert_eq!(guids, ["M3", "M4", "M5", "M6", "M7"]);
        assert!(more);
        let (msgs, more) = messages_around(&c, 1, "M8", 2, 5).unwrap().unwrap();
        assert_eq!((msgs.len(), more), (4, false));
        assert!(messages_around(&c, 1, "gone", 2, 2).unwrap().is_none());
    }

    #[test]
    fn the_message_closest_to_a_day() {
        let mut c = db();
        for (guid, date) in [("A", 1000), ("B", 5000), ("C", 5100), ("D", 9000)] {
            put(&mut c, guid, "tel:+1", "x", date, &[]);
        }
        let near = |from, to| message_near(&c, 1, from, to).unwrap().unwrap();
        assert_eq!(near(0, 0), "A", "the oldest");
        assert_eq!(near(4900, 6000), "B", "the first of that day");
        assert_eq!((near(6000, 7000), near(7500, 8500)), ("C".into(), "D".into()));
        assert_eq!(near(20_000, 21_000), "D");
        assert!(message_near(&c, 99, 0, 0).unwrap().is_none());
        assert_eq!(days_with_messages(&c, 1, 0, 6000).unwrap().len(), 1);
        assert!(days_with_messages(&c, 1, 6000, 7000).unwrap().is_empty());
    }

    #[test]
    fn reading_on_ends_at_the_newest() {
        let mut c = db();
        for i in 1..=5 {
            put(&mut c, &format!("M{i}"), "tel:+1", "x", i * 10, &[]);
        }
        let end = page_end(&c, 1, (10, 1), 2).unwrap().unwrap();
        assert_eq!(end.0, 30);
        assert_eq!(page_end(&c, 1, end, 2).unwrap(), None, "the rest fits");
    }

    #[test]
    fn the_last_message_of_each_chat() {
        let mut c = db();
        put(&mut c, "A", "tel:+1", "first", 1, &[]);
        put(&mut c, "B", "tel:+1", "second", 2, &[]);
        let last = query_chats(&c).unwrap()[0].last_message.clone().unwrap();
        assert_eq!(last.text.as_deref(), Some("second"));
        assert!(!last.is_from_me && !last.has_attachments);
    }
}
