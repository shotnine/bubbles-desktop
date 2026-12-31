//! Turning speech into text with Whisper, on this computer.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result};
use tokio::io::AsyncBufReadExt;
use tokio::process::Command;

use crate::store::Segment;

/// One at a time: a transcription uses most of the processor.
static TURN: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

fn folder() -> PathBuf {
    glib::user_data_dir().join("bubbles-speech")
}

/// Takes the words better, but gives the first ones only after a while.
/// How sure the detector has to be that somebody speaks, from 0 to 1.
const CLEAR: &str = "0.5";
const FAINT: &str = "0.2";

const CAREFUL: &[&str] = &["ggml-small.bin", "ggml-base.bin"];
/// For captions of what is playing right now.
const QUICK: &[&str] = &["ggml-base.bin", "ggml-small.bin"];

/// The captions of a video that is being transcribed while it plays.
#[derive(Clone, Default)]
pub struct Live {
    pub said: Vec<Segment>,
    pub over: bool,
}

/// By the attachment's guid.
static LIVE: std::sync::Mutex<std::collections::BTreeMap<String, Live>> = std::sync::Mutex::new(std::collections::BTreeMap::new());

pub fn live(guid: &str) -> Option<Live> {
    LIVE.lock().unwrap_or_else(|p| p.into_inner()).get(guid).cloned()
}

fn update(guid: &str, change: impl FnOnce(&mut Live)) {
    change(LIVE.lock().unwrap_or_else(|p| p.into_inner()).entry(guid.to_string()).or_default());
}

fn off_marker() -> PathBuf {
    glib::user_data_dir().join("bubbles").join("captions_off")
}

/// Whether playing a video makes captions for it.
pub fn captions_on() -> bool {
    !off_marker().exists()
}

pub fn set_captions(on: bool) {
    let path = off_marker();
    let done = if on { std::fs::remove_file(&path) } else { std::fs::write(&path, "") };
    match done {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => log::warn!("cannot save the caption choice: {e}"),
        _ => {}
    }
}

/// [`transcribe`], with quick captions in [`live`] until it is done.
pub async fn transcribe_playing(path: &Path, guid: &str) -> Result<Vec<Segment>> {
    update(guid, |l| *l = Live::default());
    let started = std::time::Instant::now();
    let first = std::sync::Once::new();
    let quick = listen(path, &[], QUICK, |s| {
        first.call_once(|| log::info!("speech: first caption after {} ms", started.elapsed().as_millis()));
        update(guid, |l| l.said.push(s));
    })
    .await;
    let said = match quick {
        // Nobody speaks; listening closer won't change that.
        Ok(said) if said.is_empty() => Ok(said),
        Ok(_) => transcribe(path).await,
        Err(e) => Err(e),
    };
    log::info!("speech: a playing video done after {} ms", started.elapsed().as_millis());
    update(guid, |l| {
        l.over = true;
        if let Ok(said) = &said {
            l.said = said.clone();
        }
    });
    said
}

struct Engine {
    program: PathBuf,
    model: PathBuf,
    /// Finds where somebody speaks. Without it Whisper invents words in silence.
    voice: PathBuf,
}

fn engine(models: &[&str]) -> Result<Engine> {
    let dir = folder();
    let own = dir.join(format!("whisper-cli{}", std::env::consts::EXE_SUFFIX));
    let program = if own.is_file() { own } else { glib::find_program_in_path("whisper-cli").unwrap_or(own) };
    let model = models.iter().map(|m| dir.join(m)).find(|m| m.is_file());
    let voice = dir.join("ggml-silero.bin");
    match model {
        Some(model) if program.is_file() && voice.is_file() => Ok(Engine { program, model, voice }),
        _ => anyhow::bail!("Whisper isn't set up. Its program and models belong in {}.", dir.display()),
    }
}

/// A folder of our own for one job, gone when it's done.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Self> {
        use crate::private_fs::Private;
        let dir = glib::user_cache_dir().join("bubbles").join(format!("speech-{}", glib::uuid_string_random()));
        std::fs::DirBuilder::new().recursive(true).private().create(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A program that opens no window of its own on Windows.
fn quiet(program: &std::ffi::OsStr) -> Command {
    #[allow(unused_mut)]
    let mut command = Command::new(program);
    #[cfg(windows)]
    command.creation_flags(crate::windows::NO_WINDOW);
    command
}

/// One that gives way to everything else.
fn in_background(program: &Path) -> Command {
    #[cfg(unix)]
    {
        let mut nice = quiet("nice".as_ref());
        nice.arg(program);
        nice
    }
    #[cfg(windows)]
    {
        let mut command = quiet(program.as_os_str());
        command.creation_flags(crate::windows::NO_WINDOW | crate::windows::LOW_PRIORITY);
        command
    }
}

/// `ffmpeg -i path options out`. False when the file has no sound in it.
async fn convert(path: &Path, options: &[&str], out: &Path) -> Result<bool> {
    let mut from = std::ffi::OsString::from("file:");
    from.push(path);
    let run = quiet("ffmpeg".as_ref())
        // A file from a message may only be read itself, not lead elsewhere.
        .args(["-nostdin", "-v", "error", "-y", "-protocol_whitelist", "file", "-i"])
        .arg(from)
        .args(["-vn", "-sn", "-dn"])
        .args(options)
        .arg(out)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .context("ffmpeg can't be started")?;
    if run.status.success() {
        return Ok(true);
    }
    let why = String::from_utf8_lossy(&run.stderr);
    if why.contains("does not contain any stream") {
        return Ok(false);
    }
    log::warn!("speech: ffmpeg failed with {}", run.status);
    anyhow::bail!("The sound in this file can't be read.")
}

/// A version of a sound file that GStreamer can play: it doesn't know CAF.
pub async fn playable(path: PathBuf) -> Result<PathBuf> {
    if !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("caf") || e.eq_ignore_ascii_case("amr")) {
        return Ok(path);
    }
    // Private, in memory, and gone at logout.
    let out = glib::user_runtime_dir().join("bubbles-playing.wav");
    anyhow::ensure!(convert(&path, &["-c:a", "pcm_s16le"], &out).await?, "There is no sound in this file.");
    Ok(out)
}

/// A copy of a voice message that browsers can play.
pub async fn to_mp3(from: &Path, to: &Path) -> Result<()> {
    anyhow::ensure!(convert(from, &["-c:a", "libmp3lame", "-q:a", "5"], to).await?, "There is no sound in this file.");
    Ok(())
}

/// What is said in a sound or video file. Empty when nobody speaks.
pub async fn transcribe(path: &Path) -> Result<Vec<Segment>> {
    listen(path, &[], CAREFUL, |_| {}).await
}

/// [`transcribe`] for what it found nobody speaking in: takes faint voices for
/// speech too. Under music or noise the words may be guesses.
pub async fn transcribe_closely(path: &Path) -> Result<Vec<Segment>> {
    let said = listen_at(FAINT, path, &[], CAREFUL, |_| {}).await?;
    Ok(if rambles(&said) { vec![] } else { said })
}

/// The same few words over and over: what Whisper makes of music.
fn rambles(said: &[Segment]) -> bool {
    let text = Segment::whole(said).to_lowercase();
    let words: Vec<&str> = text.split_whitespace().collect();
    let different: std::collections::BTreeSet<_> = words.iter().collect();
    words.len() >= 12 && different.len() * 4 < words.len()
}


/// `heard` gets each piece as soon as it is there.
async fn listen(path: &Path, options: &[&str], models: &[&str], heard: impl Fn(Segment)) -> Result<Vec<Segment>> {
    listen_at(CLEAR, path, options, models, heard).await
}

async fn listen_at(sure: &str, path: &Path, options: &[&str], models: &[&str], heard: impl Fn(Segment)) -> Result<Vec<Segment>> {
    let engine = engine(models)?;
    let _turn = TURN.acquire().await?;
    let scratch = Scratch::new()?;
    let wav = scratch.0.join("sound.wav");
    let options = [options, &["-ar", "16000", "-ac", "1", "-c:a", "pcm_s16le"]].concat();
    if !convert(path, &options, &wav).await? {
        return Ok(vec![]);
    }
    let text = scratch.0.join("text");
    let mut run = in_background(&engine.program)
        .arg("-m")
        .arg(engine.model)
        .arg("-f")
        .arg(&wav)
        .args(["-l", "auto", "-t", "4", "-np", "--suppress-nst", "-ml", "48", "-sow", "-vt", sure, "--vad", "-vm"])
        .arg(engine.voice)
        .args(["-osrt", "-of"])
        .arg(&text)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("Whisper can't be started")?;
    // "[00:00:01.000 --> 00:00:02.500]   Words"
    let mut lines = tokio::io::BufReader::new(run.stdout.take().context("no output")?).split(b'\n');
    while let Some(line) = lines.next_segment().await? {
        let line = String::from_utf8_lossy(&line);
        if let Some((times, words)) = line.strip_prefix('[').and_then(|l| l.split_once(']')) {
            Segment::from_srt(&format!("{times}\n{words}")).into_iter().for_each(&heard);
        }
    }
    let run = run.wait().await?;
    anyhow::ensure!(run.success(), "Whisper stopped with an error ({run}).");
    let srt = tokio::fs::read(text.with_extension("srt")).await.context("Whisper wrote no text")?;
    Ok(Segment::from_srt(&String::from_utf8_lossy(&srt)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_words_are_no_speech() {
        let said = |text: &str| vec![Segment { from_ms: 0, to_ms: 9000, text: text.into() }];
        assert!(rambles(&said(&"la la oh ".repeat(9))));
        assert!(!rambles(&said("No, no, no")));
        assert!(!rambles(&said("And so my fellow Americans ask not what your country can do for you ask what you can do")));
    }

    /// Needs Whisper and a recording: BUBBLES_SPEECH=file.wav cargo test speech -- --ignored
    #[tokio::test]
    #[ignore]
    async fn hears_real_speech() {
        let from = PathBuf::from(std::env::var("BUBBLES_SPEECH").unwrap());
        let said = transcribe(&from).await.unwrap();
        assert!(!said.is_empty());
        assert!(!transcribe_closely(&from).await.unwrap().is_empty());
        // Captions come in while it is still at work, and end up the same.
        let (path, mut early) = (from.clone(), 0);
        let job = tokio::spawn(async move { transcribe_playing(&path, "test").await.unwrap() });
        while !live("test").is_some_and(|l| l.over) {
            early = early.max(live("test").map_or(0, |l| l.said.len()));
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(early > 0, "captions before the end");
        assert_eq!(job.await.unwrap(), said);
        assert_eq!(live("test").unwrap().said, said);
        let dir = Scratch::new().unwrap();
        let silent = dir.0.join("silent.wav");
        assert!(convert(&from, &["-af", "volume=0"], &silent).await.unwrap());
        assert_eq!(transcribe(&silent).await.unwrap(), vec![]);
    }
}
