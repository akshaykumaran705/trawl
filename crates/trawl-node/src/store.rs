//! Append-only document segments: zstd-compressed JSON lines, rolled every
//! N records. Each record is one fetch; downstream processing (embedding,
//! indexing) reads segments and never touches the crawler's hot path.

use serde::Serialize;
use std::io::Write;
use std::path::PathBuf;
use tokio::sync::mpsc;

#[derive(Serialize)]
pub struct Record {
    pub url: String,
    pub status: u16,
    pub fetched_ms: u64,
    pub quality: f32,
    pub simhash: String,
    pub title: String,
    pub text: String,
    pub rendered: bool,
    pub links: usize,
    pub recrawl: bool,
    pub changed: Option<bool>,
}

pub fn spawn_writer(
    dir: PathBuf,
    roll_every: usize,
) -> (
    mpsc::Sender<Record>,
    tokio::task::JoinHandle<std::io::Result<()>>,
) {
    let (tx, mut rx) = mpsc::channel::<Record>(4096);
    let handle = tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&dir)?;
        let mut seg = 0usize;
        let mut count = 0usize;
        let mut enc: Option<zstd::Encoder<'static, std::fs::File>> = None;
        while let Some(rec) = rx.blocking_recv() {
            if enc.is_none() {
                let f = std::fs::File::create(dir.join(format!("segment-{seg:05}.jsonl.zst")))?;
                enc = Some(zstd::Encoder::new(f, 3)?);
            }
            let e = enc.as_mut().unwrap();
            serde_json::to_writer(&mut *e, &rec)?;
            e.write_all(b"\n")?;
            count += 1;
            if count >= roll_every {
                enc.take().unwrap().finish()?;
                seg += 1;
                count = 0;
            }
        }
        if let Some(e) = enc {
            e.finish()?;
        }
        Ok(())
    });
    (tx, handle)
}

pub fn truncate_chars(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut cut = max;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    s[..cut].to_string()
}
