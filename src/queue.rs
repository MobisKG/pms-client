use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// A scan waiting for upload: the image next to this metadata, both named by the scan id.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Pending {
    pub scan_id: String,
    pub taken_at: DateTime<Utc>,
    pub trigger: String,
    pub command_id: Option<u64>,
    /// The hotel the passport was scanned for: the only one it may be sent to.
    #[serde(default)]
    pub property_id: Option<u64>,
    pub extension: String,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default = "Utc::now")]
    pub next_at: DateTime<Utc>,
}

impl Pending {
    pub fn mime(&self) -> &'static str {
        if self.extension == "png" {
            "image/png"
        } else {
            "image/jpeg"
        }
    }
}

/// Scans on disk until the server has them, so nothing is lost to a network outage or a restart.
pub struct Queue {
    dir: PathBuf,
    max: usize,
    /// Metadata is rewritten by the uploader and by whoever notices the connection is back.
    writing: std::sync::Mutex<()>,
}

const MAX_DELAY_SECS: i64 = 3600;
/// Retries before the pauses start doubling: most failures are a blink of the network, and a scan older than
/// two minutes no longer lands in the open guest form.
const QUICK: [i64; 3] = [2, 5, 10];
/// A scan nobody could take for this long is of no use, and a passport image must not lie here for ever.
const MAX_AGE_DAYS: i64 = 7;

impl Queue {
    pub fn open(dir: &Path, max: usize) -> anyhow::Result<Self> {
        std::fs::create_dir_all(dir)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            max,
            writing: std::sync::Mutex::new(()),
        })
    }

    /// Before the first scan of a run: leftovers of a crash go, and so do scans of another hotel. Scans queued
    /// by versions that did not note the hotel belong to the current one; with none they belong to nobody.
    pub fn settle(&self, property_id: Option<u64>) {
        self.sweep();
        for mut p in self.all() {
            let owner = p.property_id.or(property_id);
            if owner.is_none() || (property_id.is_some() && owner != property_id) {
                tracing::warn!(scan_id = %p.scan_id, "queued scan is not of this hotel, deleting");
                self.remove(&p);
            } else if p.property_id.is_none() {
                p.property_id = owner;
                if let Err(e) = self.write_meta(&p) {
                    tracing::error!("cannot update queued scan: {e:#}");
                }
            }
        }
    }

    /// Deletes images without readable metadata and the other way round; only files named as ours are touched.
    fn sweep(&self) {
        // Metadata that cannot be read right now (an antivirus has it) is not a leftover.
        let whole = |id: &str| match std::fs::read(self.meta_path(id)) {
            Ok(b) => {
                serde_json::from_slice::<Pending>(&b).is_ok_and(|p| self.image_path(&p).exists())
            }
            Err(e) => e.kind() != std::io::ErrorKind::NotFound,
        };
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        for path in entries.filter_map(|e| e.ok().map(|e| e.path())) {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let Some((id, rest)) = name.split_once('.') else {
                continue;
            };
            let ours = uuid::Uuid::parse_str(id).is_ok()
                && matches!(rest, "jpg" | "png" | "json" | "json.tmp");
            if ours && (rest == "json.tmp" || !whole(id)) {
                tracing::warn!(file = %name, "leftover in the queue, deleting");
                delete(&path);
            }
        }
    }

    pub fn clear(&self) {
        for p in self.all() {
            self.remove(&p);
        }
        self.sweep();
    }

    pub fn is_full(&self) -> bool {
        self.len() >= self.max
    }

    fn meta_path(&self, scan_id: &str) -> PathBuf {
        self.dir.join(format!("{scan_id}.json"))
    }

    pub fn image_path(&self, p: &Pending) -> PathBuf {
        self.dir.join(format!("{}.{}", p.scan_id, p.extension))
    }

    /// The image goes first and the metadata last, so a half-written entry is never picked up.
    pub fn push(&self, p: &Pending, image: &[u8]) -> anyhow::Result<()> {
        if self.is_full() {
            anyhow::bail!("upload queue is full ({} scans)", self.max);
        }
        let image_path = self.image_path(p);
        let saved = write_synced(&image_path, image).and_then(|()| self.write_meta(p));
        if saved.is_err() {
            // A passport image nobody will ever send must not stay behind.
            delete(&image_path);
            delete(&self.dir.join(format!("{}.json.tmp", p.scan_id)));
        }
        saved
    }

    fn write_meta(&self, p: &Pending) -> anyhow::Result<()> {
        let tmp = self.dir.join(format!("{}.json.tmp", p.scan_id));
        write_synced(&tmp, &serde_json::to_vec(p)?)?;
        std::fs::rename(&tmp, self.meta_path(&p.scan_id))?;
        Ok(())
    }

    pub fn all(&self) -> Vec<Pending> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut items: Vec<Pending> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
            .filter_map(|p| std::fs::read(&p).ok())
            .filter_map(|b| serde_json::from_slice(&b).ok())
            .collect();
        items.sort_by_key(|p| p.taken_at);
        items
    }

    pub fn len(&self) -> usize {
        self.all().len()
    }

    /// Ready to be sent, the newest first: that is the one someone is waiting for.
    pub fn due(&self, now: DateTime<Utc>) -> Vec<Pending> {
        // Further off than any pause can be: the clock was moved back.
        let far = now + chrono::Duration::seconds(MAX_DELAY_SECS);
        let mut items = self.all();
        items.retain(|p| p.next_at <= now || p.next_at > far);
        items.reverse();
        items
    }

    /// When the next scan falls due.
    pub fn next_due(&self) -> Option<DateTime<Utc>> {
        self.all().iter().map(|p| p.next_at).min()
    }

    /// The connection is back: nothing waits out its pause.
    pub fn hurry(&self, now: DateTime<Utc>) {
        for mut p in self.all().into_iter().filter(|p| p.next_at > now) {
            let _writing = self.writing.lock().unwrap_or_else(|e| e.into_inner());
            // Sent and removed since the list was read.
            if !self.meta_path(&p.scan_id).exists() {
                continue;
            }
            p.next_at = now;
            if let Err(e) = self.write_meta(&p) {
                tracing::error!("cannot update queued scan: {e:#}");
            }
        }
    }

    /// Tried for long and to no avail; the attempts guard against a clock that jumped.
    pub fn is_stale(p: &Pending, now: DateTime<Utc>) -> bool {
        p.attempts >= 20 && now - p.taken_at > chrono::Duration::days(MAX_AGE_DAYS)
    }

    /// The image goes first: metadata without it is dropped by the uploader, an image alone would stay for good.
    /// False when something would not go.
    pub fn remove(&self, p: &Pending) -> bool {
        let _writing = self.writing.lock().unwrap_or_else(|e| e.into_inner());
        delete(&self.image_path(p)) && delete(&self.meta_path(&p.scan_id))
    }

    /// A few quick retries, then 30 s, 1 min, 2 min … capped at an hour.
    pub fn postpone(&self, mut p: Pending, now: DateTime<Utc>) -> anyhow::Result<Pending> {
        p.attempts = p.attempts.saturating_add(1);
        let n = p.attempts as usize;
        let delay = match QUICK.get(n - 1) {
            Some(s) => *s,
            None => (30i64 << (n - 1 - QUICK.len()).min(10)).min(MAX_DELAY_SECS),
        };
        p.next_at = now + chrono::Duration::seconds(delay);
        let _writing = self.writing.lock().unwrap_or_else(|e| e.into_inner());
        self.write_meta(&p)?;
        Ok(p)
    }
}

/// True when the file is gone.
fn delete(path: &Path) -> bool {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            tracing::error!("cannot delete {}: {e}", path.display());
            false
        }
        _ => true,
    }
}

/// On disk for real before the call returns: a desk PC gets switched off at the wall.
fn write_synced(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;
    let mut file = std::fs::File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending(id: &str) -> Pending {
        Pending {
            scan_id: id.into(),
            taken_at: Utc::now(),
            trigger: "lid".into(),
            command_id: None,
            property_id: Some(1),
            extension: "jpg".into(),
            attempts: 0,
            next_at: Utc::now(),
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rooms-client-{name}-{}", uuid::Uuid::new_v4()));
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn survives_reopen_and_removes_both_files() -> anyhow::Result<()> {
        let dir = temp_dir("reopen");
        let q = Queue::open(&dir, 10)?;
        let p = pending("a");
        q.push(&p, b"img")?;

        let q = Queue::open(&dir, 10)?;
        assert_eq!(q.all(), vec![p.clone()]);
        q.remove(&p);
        assert_eq!(q.len(), 0);
        assert!(!q.image_path(&p).exists());
        Ok(())
    }

    #[test]
    fn backoff_grows_and_hides_until_due() -> anyhow::Result<()> {
        let dir = temp_dir("backoff");
        let q = Queue::open(&dir, 10)?;
        let now = Utc::now();
        let p = pending("b");
        q.push(&p, b"img")?;

        let mut many = p;
        for pause in [2, 5, 10, 30, 60] {
            many = q.postpone(many, now)?;
            assert_eq!((many.next_at - now).num_seconds(), pause);
        }
        assert!(q.due(now).is_empty());
        assert_eq!(q.due(now + chrono::Duration::seconds(61)).len(), 1);

        for _ in 0..20 {
            many = q.postpone(many, now)?;
        }
        assert_eq!((many.next_at - now).num_seconds(), MAX_DELAY_SECS);
        // A clock set back by a day does not freeze it, and neither does a connection that came back.
        assert_eq!(q.due(now - chrono::Duration::days(1)).len(), 1);
        q.hurry(now);
        assert_eq!(q.due(now).len(), 1);
        Ok(())
    }

    #[test]
    fn refuses_past_the_limit() -> anyhow::Result<()> {
        let dir = temp_dir("limit");
        let q = Queue::open(&dir, 1)?;
        q.push(&pending("c"), b"img")?;
        assert!(q.push(&pending("d"), b"img").is_err());
        Ok(())
    }

    #[test]
    fn scans_of_another_hotel_never_stay() -> anyhow::Result<()> {
        let dir = temp_dir("hotels");
        let q = Queue::open(&dir, 10)?;
        let (mut ours, mut old, mut other) = (pending("e"), pending("f"), pending("g"));
        ours.property_id = Some(1);
        old.property_id = None;
        other.property_id = Some(2);
        for p in [&ours, &old, &other] {
            q.push(p, b"img")?;
        }
        q.settle(Some(1));
        let left = q.all();
        assert_eq!(left.len(), 2);
        assert!(left.iter().all(|p| p.property_id == Some(1)));
        assert!(!q.image_path(&other).exists());

        // Not paired: what is known to belong to a hotel waits for it, the rest goes.
        q.push(&old, b"img")?;
        q.settle(None);
        assert_eq!(q.all().len(), 1);
        Ok(())
    }

    #[test]
    fn leftovers_are_swept_and_strangers_left_alone() -> anyhow::Result<()> {
        let dir = temp_dir("sweep");
        let q = Queue::open(&dir, 10)?;
        let keep = pending(&uuid::Uuid::new_v4().to_string());
        q.push(&keep, b"img")?;
        let lost = uuid::Uuid::new_v4();
        let broken = uuid::Uuid::new_v4();
        std::fs::write(dir.join(format!("{lost}.jpg")), b"img")?;
        std::fs::write(dir.join(format!("{broken}.jpg")), b"img")?;
        std::fs::write(dir.join(format!("{broken}.json")), b"")?;
        std::fs::write(dir.join("notes.json"), b"mine")?;
        q.settle(Some(1));
        assert_eq!(q.all(), vec![keep]);
        assert_eq!(std::fs::read_dir(&dir)?.count(), 3);
        Ok(())
    }
}
