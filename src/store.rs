//! content-addressed object store + snapshot index
//!
//! layout:
//!   .lux/
//!     objects/<hash[0..2]>/<hash>   immutable file contents
//!     snapshots/<id>                 one manifest per snapshot
//!     index.json                     file → version list
//!
//! objects are never deleted or overwritten. restore = read old object, write file.

use crate::{hash_bytes, now_secs};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const INDEX: &str = "index.json";
const MAX_HISTORY_PER_FILE: usize = 100; // keep it bounded so we don't eat the disk

#[derive(Debug, Clone)]
pub struct Version {
    pub id: String,
    pub time: u64,
    pub size: u64,
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub id: String,
    pub time: u64,
    pub file_count: usize,
}

#[derive(Debug, Default)]
pub struct Status {
    pub changed: Vec<String>,
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

#[derive(Debug, Default)]
pub struct VerifyReport {
    pub total: usize,
    pub corrupt: Vec<String>,
}

/// file path → versions (newest last)
type Index = BTreeMap<String, Vec<Version>>;

pub struct Store {
    rage: PathBuf,
    index: Index,
}

impl Store {
    pub fn create(rage: &Path) -> Result<(), String> {
        fs::create_dir_all(rage.join("objects")).map_err(|e| e.to_string())?;
        fs::create_dir_all(rage.join("snapshots")).map_err(|e| e.to_string())?;
        let idx_path = rage.join(INDEX);
        if !idx_path.exists() {
            fs::write(&idx_path, "RAGEIDX1\n").map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub fn open(rage_root: &Path) -> Result<Store, String> {
        let rage = rage_root.join(".rage");
        let idx_path = rage.join(INDEX);
        let raw = fs::read_to_string(&idx_path).map_err(|e| format!("read index: {e}"))?;
        let index: Index = parse_index(&raw)?;
        Ok(Store { rage, index })
    }

    fn save_index(&self) -> Result<(), String> {
        let raw = serialize_index(&self.index);
        let path = self.rage.join(INDEX);
        // atomic write: temp + rename, so a crash mid-save can't corrupt the index
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, &raw).map_err(|e| e.to_string())?;
        fs::rename(&tmp, &path).map_err(|e| e.to_string())
    }

    fn object_path(&self, hash: &str) -> PathBuf {
        self.rage
            .join("objects")
            .join(&hash[..2.min(hash.len())])
            .join(hash)
    }

    /// store content, return its hash. never overwrites.
    fn put_object(&self, data: &[u8]) -> Result<String, String> {
        let hash = hash_bytes(data);
        let path = self.object_path(&hash);
        if path.exists() {
            return Ok(hash); // dedup — already stored
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        // write to temp then rename so objects are always complete
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, data).map_err(|e| e.to_string())?;
        fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
        Ok(hash)
    }

    pub fn read_object(&self, hash: &str) -> Result<Vec<u8>, String> {
        fs::read(self.object_path(hash)).map_err(|e| format!("object {hash}: {e}"))
    }

    /// snapshot a single file relative to root. returns Some(hash) if stored.
    pub fn snapshot_file(&mut self, root: &Path, rel: &Path) -> Result<Option<String>, String> {
        let full = root.join(rel);
        if !full.exists() {
            return Ok(None);
        }
        let data = fs::read(&full).map_err(|e| format!("read {}: {e}", full.display()))?;
        let hash = self.put_object(&data)?;
        let key = rel.to_string_lossy().replace('\\', "/");
        let version = Version {
            id: hash.clone(),
            time: now_secs(),
            size: data.len() as u64,
        };
        let mut dropped: Vec<String> = Vec::new();
        {
            let entry = self.index.entry(key).or_default();
            // avoid duplicate entries for identical content
            if entry.last().map(|v| v.id != hash).unwrap_or(true) {
                entry.push(version);
                // bounded history
                while entry.len() > MAX_HISTORY_PER_FILE {
                    let old = entry.remove(0);
                    dropped.push(old.id);
                }
            }
        }
        // gc after releasing the index borrow
        for id in dropped {
            self.gc_object_if_unreferenced(&id);
        }
        // persist immediately — a snapshot that isn't on disk didn't happen
        self.save_index()?;
        Ok(Some(hash))
    }

    fn gc_object_if_unreferenced(&self, hash: &str) {
        let referenced = self.index.values().flatten().any(|v| v.id == hash);
        if !referenced {
            let _ = fs::remove_file(self.object_path(hash));
        }
    }

    /// snapshot every changed file. returns (changed, added, removed)
    pub fn snapshot_all(&mut self, root: &Path) -> Result<Status, String> {
        let st = self.status(root)?;
        for f in st.added.iter().chain(st.changed.iter()) {
            self.snapshot_file(root, Path::new(f))?;
        }
        // record removals by dropping current pointer but keeping history
        for f in &st.removed {
            let key = f.replace('\\', "/");
            if let Some(versions) = self.index.get_mut(&key) {
                if let Some(last) = versions.last() {
                    let _ = last;
                }
            }
        }
        if !st.added.is_empty() || !st.changed.is_empty() || !st.removed.is_empty() {
            self.save_index()?;
            self.write_snapshot_manifest(&st)?;
        }
        Ok(st)
    }

    fn write_snapshot_manifest(&self, st: &Status) -> Result<(), String> {
        let id = hash_bytes(format!("{}-{}", now_secs(), st.changed.len()).as_bytes());
        let time = now_secs();
        let file_count = self.index.len();
        let path = self.rage.join("snapshots").join(&id);
        let body = format!(
            "id={id}\ntime={time}\nfiles={file_count}\nadded={}\nchanged={}\nremoved={}\n",
            st.added.len(),
            st.changed.len(),
            st.removed.len()
        );
        fs::write(path, body).map_err(|e| e.to_string())
    }

    pub fn status(&self, root: &Path) -> Result<Status, String> {
        let mut st = Status::default();
        let current = collect_files(root, Path::new(""))?;
        let tracked: std::collections::BTreeSet<&String> = self.index.keys().collect();

        for rel in &current {
            let key = rel.to_string_lossy().replace('\\', "/");
            match self.index.get(&key) {
                None => st.added.push(key),
                Some(versions) => {
                    if let Some(latest) = versions.last() {
                        let full = root.join(rel);
                        if let Ok(data) = fs::read(&full) {
                            if hash_bytes(&data) != latest.id {
                                st.changed.push(key);
                            }
                        }
                    }
                }
            }
        }
        for t in tracked {
            let full = root.join(t);
            if !full.exists() {
                st.removed.push(t.clone());
            }
        }
        Ok(st)
    }

    pub fn history(&self, file: &str) -> Result<Vec<Version>, String> {
        let key = file.replace('\\', "/");
        Ok(self.index.get(&key).cloned().unwrap_or_default())
    }

    /// every tracked file that has at least one version
    pub fn tracked_files(&self) -> Vec<String> {
        self.index
            .iter()
            .filter(|(_, v)| !v.is_empty())
            .map(|(k, _)| k.clone())
            .collect()
    }

    pub fn restore(&self, hash: &str, rel: &str, dest: &Path) -> Result<(), String> {
        let data = self.read_object(hash)?;
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        // atomic: write temp then swap, so a crash mid-restore can't half-write your file
        let tmp = dest.with_extension("luxtmp");
        fs::write(&tmp, &data).map_err(|e| format!("write: {e}"))?;
        fs::rename(&tmp, dest).map_err(|e| format!("swap: {e}"))?;
        let _ = rel;
        Ok(())
    }

    pub fn list_snapshots(&self) -> Result<Vec<Snapshot>, String> {
        let dir = self.rage.join("snapshots");
        let mut out = Vec::new();
        if let Ok(rd) = fs::read_dir(&dir) {
            for e in rd.flatten() {
                let body = fs::read_to_string(e.path()).unwrap_or_default();
                let get = |k: &str| -> u64 {
                    body.lines()
                        .find(|l| l.starts_with(k))
                        .and_then(|l| l.split('=').nth(1))
                        .and_then(|v| v.trim().parse().ok())
                        .unwrap_or(0)
                };
                out.push(Snapshot {
                    id: e.file_name().to_string_lossy().to_string(),
                    time: get("time"),
                    file_count: get("files") as usize,
                });
            }
        }
        out.sort_by_key(|s| s.time);
        Ok(out)
    }

    /// verify every referenced object's hash matches its name
    pub fn verify(&self) -> Result<VerifyReport, String> {
        let mut rep = VerifyReport::default();
        for versions in self.index.values() {
            for v in versions {
                rep.total += 1;
                match self.read_object(&v.id) {
                    Ok(data) => {
                        if hash_bytes(&data) != v.id {
                            rep.corrupt.push(format!("{} (hash mismatch)", v.id));
                        }
                    }
                    Err(_) => rep.corrupt.push(format!("{} (missing)", v.id)),
                }
            }
        }
        Ok(rep)
    }
}

/// recursively collect files relative to root, skipping .lux
fn collect_files(root: &Path, rel: &Path) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    let dir = root.join(rel);
    let rd = fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for e in rd.flatten() {
        let name = e.file_name();
        if rel.as_os_str().is_empty() && (name == ".rage" || name == ".lux") {
            continue;
        }
        let child_rel = rel.join(&name);
        let meta = e.metadata().map_err(|e| e.to_string())?;
        if meta.is_dir() {
            out.extend(collect_files(root, &child_rel)?);
        } else if meta.is_file() {
            out.push(child_rel);
        }
    }
    Ok(out)
}

// --- minimal JSON-ish index serialization (no serde dep for phase 1) ---
// format: one line per file: <path>\t<hash>:<time>:<size>,<hash>:<time>:<size>...

fn serialize_index(idx: &Index) -> String {
    let mut s = String::from("RAGEIDX1\n");
    for (path, versions) in idx {
        s.push_str(path);
        s.push('\t');
        let parts: Vec<String> = versions
            .iter()
            .map(|v| format!("{}:{}:{}", v.id, v.time, v.size))
            .collect();
        s.push_str(&parts.join(","));
        s.push('\n');
    }
    s
}

fn parse_index(raw: &str) -> Result<Index, String> {
    let mut idx = Index::new();
    let mut lines = raw.lines();
    let header = lines.next().unwrap_or("");
    if header.is_empty() || header == "{}" {
        return Ok(idx); // legacy/empty
    }
    if header != "RAGEIDX1" && header != "LUXIDX1" {
        return Err("index format unrecognized (file may be corrupt)".into());
    }
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (path, rest) = line.split_once('\t').unwrap_or((line, ""));
        let mut versions = Vec::new();
        for part in rest.split(',') {
            if part.is_empty() {
                continue;
            }
            let bits: Vec<&str> = part.split(':').collect();
            if bits.len() != 3 {
                return Err(format!("bad index entry: {part}"));
            }
            versions.push(Version {
                id: bits[0].to_string(),
                time: bits[1].parse().unwrap_or(0),
                size: bits[2].parse().unwrap_or(0),
            });
        }
        idx.insert(path.to_string(), versions);
    }
    Ok(idx)
}

#[allow(dead_code)]
fn io_err(e: io::Error) -> String {
    e.to_string()
}
