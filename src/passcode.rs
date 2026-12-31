//! The passcode of the hidden conversations. Only a salted, slow hash of it is
//! kept. It guards what the app shows; the messages on disk are not encrypted.

use std::io::Write;
use std::path::{Path, PathBuf};

use sha2::Sha256;

pub const SHORTEST: usize = 4;
const ROUNDS: u32 = 600_000;
/// Wrong tries before one has to wait.
const FREE_TRIES: u32 = 5;

/// What is in the file.
#[derive(Clone, Debug, PartialEq)]
struct Kept {
    rounds: u32,
    salt: [u8; 16],
    hash: [u8; 32],
    /// Wrong tries in a row, and when the last one was.
    wrong: u32,
    last_wrong: i64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Answer {
    Right,
    Wrong,
    /// Too many wrong ones: not looked at, for this many seconds.
    Wait(i64),
}

fn hash(passcode: &str, salt: &[u8; 16], rounds: u32) -> [u8; 32] {
    let mut out = [0; 32];
    pbkdf2::pbkdf2::<hmac::Hmac<Sha256>>(passcode.as_bytes(), salt, rounds, &mut out);
    out
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != 2 * N || !text.is_ascii() {
        return None;
    }
    let mut out = [0; N];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

impl Kept {
    fn read(path: &Path) -> std::io::Result<Option<Self>> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let parts: Vec<&str> = text.split_whitespace().collect();
        let kept = (|| match parts[..] {
            ["v1", rounds, salt, hash, wrong, last_wrong] => Some(Self {
                rounds: rounds.parse().ok()?,
                salt: from_hex(salt)?,
                hash: from_hex(hash)?,
                wrong: wrong.parse().ok()?,
                last_wrong: last_wrong.parse().ok()?,
            }),
            _ => None,
        })();
        // Never take a damaged file for "no passcode".
        kept.map(Some).ok_or_else(|| std::io::Error::other("the passcode file is damaged"))
    }

    fn write(&self, path: &Path) -> std::io::Result<()> {
        use crate::private_fs::Private;
        let new = path.with_extension("new");
        let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).private().open(&new)?;
        let Self { rounds, salt, hash, wrong, last_wrong } = self;
        writeln!(file, "v1 {rounds} {} {} {wrong} {last_wrong}", to_hex(salt), to_hex(hash))?;
        file.sync_all()?;
        std::fs::rename(&new, path)
    }

    /// Seconds from `now` until another try is looked at.
    fn wait(&self, now: i64) -> i64 {
        if self.wrong < FREE_TRIES {
            return 0;
        }
        let pause = (30i64 << (self.wrong - FREE_TRIES).min(7)).min(3600);
        // A clock set back must not make it longer.
        (self.last_wrong + pause - now).clamp(0, pause)
    }
}

pub fn path() -> PathBuf {
    glib::user_data_dir().join("bubbles").join("hidden_passcode")
}

pub fn is_set() -> bool {
    path().exists()
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn set_in(path: &Path, passcode: &str, rounds: u32) -> std::io::Result<()> {
    let mut salt = [0; 16];
    getrandom::getrandom(&mut salt).map_err(std::io::Error::other)?;
    Kept { rounds, salt, hash: hash(passcode, &salt, rounds), wrong: 0, last_wrong: 0 }.write(path)
}

fn check_in(path: &Path, passcode: &str, now: i64) -> std::io::Result<Answer> {
    let mut kept = Kept::read(path)?.ok_or_else(|| std::io::Error::other("there is no passcode"))?;
    let wait = kept.wait(now);
    if wait > 0 {
        return Ok(Answer::Wait(wait));
    }
    let given = hash(passcode, &kept.salt, kept.rounds);
    let differs = given.iter().zip(&kept.hash).fold(0, |all, (a, b)| all | (a ^ b));
    if differs == 0 {
        if kept.wrong > 0 {
            kept.wrong = 0;
            kept.write(path)?;
        }
        return Ok(Answer::Right);
    }
    kept.wrong = kept.wrong.saturating_add(1);
    kept.last_wrong = now;
    kept.write(path)?;
    Ok(Answer::Wrong)
}

/// Slow on purpose: not for the main thread.
pub fn set(passcode: &str) -> std::io::Result<()> {
    set_in(&path(), passcode, ROUNDS)
}

/// Slow on purpose: not for the main thread.
pub fn check(passcode: &str) -> std::io::Result<Answer> {
    check_in(&path(), passcode, now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_as_the_standard_says() {
        // PBKDF2-HMAC-SHA256, a published test value.
        let mut out = [0; 32];
        pbkdf2::pbkdf2::<hmac::Hmac<Sha256>>(b"password", b"salt", 2, &mut out);
        assert_eq!(to_hex(&out), "ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43");
    }

    #[test]
    fn only_the_right_one_opens() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("p");
        assert!(check_in(&file, "", 0).is_err(), "nothing set opens nothing");
        set_in(&file, "blåbær 1", 3).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert!(!std::fs::read_to_string(&file).unwrap().contains("bær"));
        assert_eq!(check_in(&file, "blåbær 1", 0).unwrap(), Answer::Right);
        assert_eq!(check_in(&file, "blåbær", 0).unwrap(), Answer::Wrong);
        assert_eq!(check_in(&file, "", 0).unwrap(), Answer::Wrong);
        // The same passcode never looks the same.
        let before = std::fs::read_to_string(&file).unwrap();
        set_in(&file, "blåbær 1", 3).unwrap();
        assert_ne!(before, std::fs::read_to_string(&file).unwrap());
        std::fs::write(&file, "v1 garbage").unwrap();
        assert!(check_in(&file, "blåbær 1", 0).is_err(), "damaged is not open");
    }

    #[test]
    fn guessing_gets_slower() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("p");
        set_in(&file, "right", 1).unwrap();
        for _ in 0..FREE_TRIES {
            assert_eq!(check_in(&file, "guess", 1000).unwrap(), Answer::Wrong);
        }
        // Not even the right one, until the time is up.
        assert_eq!(check_in(&file, "right", 1010).unwrap(), Answer::Wait(20));
        assert_eq!(check_in(&file, "guess", 1030).unwrap(), Answer::Wrong);
        assert_eq!(check_in(&file, "guess", 1031).unwrap(), Answer::Wait(59));
        // A clock set back doesn't lock it for longer.
        assert_eq!(check_in(&file, "guess", 5).unwrap(), Answer::Wait(60));
        assert_eq!(check_in(&file, "right", 1090).unwrap(), Answer::Right);
        assert_eq!(check_in(&file, "guess", 1090).unwrap(), Answer::Wrong);
        assert_eq!(check_in(&file, "right", 1090).unwrap(), Answer::Right, "counting starts over");
        let long = Kept { rounds: 1, salt: [0; 16], hash: [0; 32], wrong: u32::MAX, last_wrong: 0 };
        assert_eq!(long.wait(0), 3600);
    }
}
