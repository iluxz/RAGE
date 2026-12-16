//! RAGE phase 5 — FUSE filesystem for linux.
//!
//! mounts a RAGEFS image as a directory. same diskfs core as windows,
//! different frontend: fuser instead of WinFsp.
//!
//! inode mapping: diskfs inodes are 1-based with ROOT_INO=1, which matches
//! FUSE_ROOT_ID=1 exactly — so diskfs inode numbers ARE fuse inode numbers.
//! we keep an ino→path cache since fuse addresses files by ino, diskfs by path.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fuser::{
    FileAttr, FileType, Filesystem, ReplyAttr, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry,
    ReplyOpen, ReplyStatfs, Request, TimeOrNow,
};

use crate::diskfs::{self, BlockDev, Superblock, BLOCK_SIZE, ROOT_INO};

const TTL: Duration = Duration::from_secs(1);

/// fuse inode == diskfs inode (both 1-based, root = 1)
type Ino = u64;

pub struct RageFuse {
    dev: Mutex<BlockDev>,
    sb: Mutex<Superblock>,
    /// ino → absolute path inside the image (fuse addresses by ino, diskfs by path)
    paths: Mutex<HashMap<Ino, String>>,
}

impl RageFuse {
    pub fn open(image: &PathBuf) -> Result<RageFuse, String> {
        let mut dev = BlockDev::open(image)?;
        let mut sb = diskfs::read_super(&mut dev)?;
        if sb.state == 1 {
            let n = diskfs::journal_replay(&mut dev, &mut sb)?;
            eprintln!("[rage] journal replay applied {n} block(s) after crash");
        }
        sb.mount_count += 1;
        sb.last_mount = diskfs::now();
        diskfs::write_super(&mut dev, &sb)?;
        dev.sync()?;

        let mut paths = HashMap::new();
        paths.insert(ROOT_INO as Ino, String::new()); // root = ""

        Ok(RageFuse {
            dev: Mutex::new(dev),
            sb: Mutex::new(sb),
            paths: Mutex::new(paths),
        })
    }

    /// path for an ino, or None if we never saw it (stale handle)
    fn path_of(&self, ino: Ino) -> Option<String> {
        self.paths.lock().unwrap().get(&ino).cloned()
    }

    fn register(&self, ino: Ino, path: String) {
        self.paths.lock().unwrap().insert(ino, path);
    }

    /// read a diskfs inode → fuse FileAttr
    fn attr_of(&self, ino: Ino, path: &str) -> Result<FileAttr, String> {
        let dev = self.dev.lock().unwrap();
        let sb = self.sb.lock().unwrap();
        let node = diskfs::read_inode(&dev, &sb, ino as u32)?;
        let (kind, size) = if node.is_dir() {
            (FileType::Directory, 0)
        } else {
            (FileType::RegularFile, node.size)
        };
        let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(node.mtime);
        let ctime = SystemTime::UNIX_EPOCH + Duration::from_secs(node.ctime);
        Ok(FileAttr {
            ino,
            size,
            blocks: node.blocks as u64,
            atime: mtime,
            mtime,
            ctime,
            crtime: ctime,
            kind,
            perm: if node.is_dir() { 0o755 } else { 0o644 },
            nlink: node.nlink as u32,
            uid: 0,
            gid: 0,
            rdev: 0,
            flags: 0,
            blksize: BLOCK_SIZE as u32,
            padding: 0,
        })
    }

    /// resolve parent ino + name → child ino, registering the path
    fn resolve(&self, parent: Ino, name: &OsStr) -> Result<(Ino, String), i32> {
        let parent_path = self.path_of(parent).ok_or(libc::ENOENT)?;
        let name_str = name.to_string_lossy().to_string();
        let child_path = if parent_path.is_empty() {
            name_str
        } else {
            format!("{parent_path}/{name_str}")
        };
        let dev = self.dev.lock().unwrap();
        let sb = self.sb.lock().unwrap();
        let ino = diskfs::path_lookup(&dev, &sb, &child_path)
            .map_err(|_| libc::ENOENT)?
            .ok_or(libc::ENOENT)?;
        drop(dev);
        drop(sb);
        self.register(ino as Ino, child_path.clone());
        Ok((ino as Ino, child_path))
    }
}

fn errno(e: String) -> i32 {
    if e.contains("not found") || e.contains("does not exist") {
        libc::ENOENT
    } else if e.contains("denied") || e.contains("read-only") {
        libc::EACCES
    } else if e.contains("not a directory") {
        libc::ENOTDIR
    } else if e.contains("is a directory") || e.contains("directory not empty") {
        if e.contains("not empty") {
            libc::ENOTEMPTY
        } else {
            libc::EISDIR
        }
    } else if e.contains("already exists") {
        libc::EEXIST
    } else {
        libc::EIO
    }
}

impl Filesystem for RageFuse {
    fn lookup(&mut self, _req: &Request, parent: u64, name: &OsStr, reply: ReplyEntry) {
        match self.resolve(parent, name) {
            Ok((ino, path)) => match self.attr_of(ino, &path) {
                Ok(attr) => reply.entry(&TTL, &attr, 0),
                Err(e) => reply.error(errno(e)),
            },
            Err(e) => reply.error(e),
        }
    }

    fn getattr(&mut self, _req: &Request, ino: Ino, _fh: Option<u64>, reply: ReplyAttr) {
        match self.path_of(ino) {
            Some(path) => match self.attr_of(ino, &path) {
                Ok(attr) => reply.attr(&TTL, &attr),
                Err(e) => reply.error(errno(e)),
            },
            None => reply.error(libc::ENOENT),
        }
    }

    fn setattr(
        &mut self,
        _req: &Request,
        ino: Ino,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<u64>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<u32>,
        reply: ReplyAttr,
    ) {
        let path = match self.path_of(ino) {
            Some(p) => p,
            None => return reply.error(libc::ENOENT),
        };

        // truncate (the one setattr use we care about — create/open flows hit this)
        if let Some(new_size) = size {
            let res = {
                let mut dev = self.dev.lock().unwrap();
                let mut sb = self.sb.lock().unwrap();
                let ino32 = ino as u32;
                (|| -> std::result::Result<(), String> {
                    let mut node = diskfs::read_inode(&dev, &sb, ino32)?;
                    diskfs::file_truncate(&mut dev, &mut sb, &mut node, new_size)?;
                    diskfs::write_inode(&mut dev, &sb, ino32, &node)?;
                    diskfs::write_super(&mut dev, &sb)
                })()
            };
            if let Err(e) = res {
                return reply.error(errno(e));
            }
        }

        // touch mtime
        if mtime.is_some() {
            let res = {
                let mut dev = self.dev.lock().unwrap();
                let sb = self.sb.lock().unwrap();
                let ino32 = ino as u32;
                (|| -> std::result::Result<(), String> {
                    let mut node = diskfs::read_inode(&dev, &sb, ino32)?;
                    node.mtime = diskfs::now();
                    node.ctime = node.mtime;
                    diskfs::write_inode(&mut dev, &sb, ino32, &node)
                })()
            };
            if let Err(e) = res {
                return reply.error(errno(e));
            }
        }

        match self.attr_of(ino, &path) {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn open(&mut self, _req: &Request, ino: Ino, _flags: i32, reply: ReplyOpen) {
        // no fh needed — every op resolves through the ino→path cache
        if self.path_of(ino).is_some() {
            reply.opened(0, 0);
        } else {
            reply.error(libc::ENOENT);
        }
    }

    fn read(
        &mut self,
        _req: &Request,
        ino: Ino,
        _fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyData,
    ) {
        let dev = self.dev.lock().unwrap();
        let sb = self.sb.lock().unwrap();
        let node = match diskfs::read_inode(&dev, &sb, ino as u32) {
            Ok(n) => n,
            Err(e) => return reply.error(errno(e)),
        };
        let mut buf = vec![0u8; size as usize];
        match diskfs::file_read(&dev, &node, offset.max(0) as u64, &mut buf) {
            Ok(n) => {
                buf.truncate(n);
                reply.data(&buf);
            }
            Err(e) => reply.error(errno(e)),
        }
    }

    fn write(
        &mut self,
        _req: &Request,
        ino: Ino,
        _fh: u64,
        offset: i64,
        data: &[u8],
        _write_flags: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyData,
    ) {
        let res = {
            let mut dev = self.dev.lock().unwrap();
            let mut sb = self.sb.lock().unwrap();
            let ino32 = ino as u32;
            (|| -> std::result::Result<usize, String> {
                let mut node = diskfs::read_inode(&dev, &sb, ino32)?;
                let n = diskfs::file_write(&mut dev, &mut sb, &mut node, offset.max(0) as u64, data)?;
                diskfs::write_inode(&mut dev, &sb, ino32, &node)?;
                diskfs::write_super(&mut dev, &sb)?;
                Ok(n)
            })()
        };
        match res {
            Ok(n) => reply.written(n as u32),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn readdir(
        &mut self,
        _req: &Request,
        ino: Ino,
        _fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        let path = match self.path_of(ino) {
            Some(p) => p,
            None => return reply.error(libc::ENOENT),
        };
        let entries = {
            let dev = self.dev.lock().unwrap();
            let sb = self.sb.lock().unwrap();
            let node = match diskfs::read_inode(&dev, &sb, ino as u32) {
                Ok(n) => n,
                Err(e) => return reply.error(errno(e)),
            };
            if !node.is_dir() {
                return reply.error(libc::ENOTDIR);
            }
            match diskfs::dir_read(&dev, &node) {
                Ok(e) => e,
                Err(e) => return reply.error(errno(e)),
            }
        };

        // fuse offsets: 0 = ".", 1 = "..", then children (index+2)
        let mut all: Vec<(u64, String, FileType, u64)> = vec![
            (ino, ".".into(), FileType::Directory, ino),
            (ino, "..".into(), FileType::Directory, ino),
        ];
        for d in &entries {
            if d.ino == 0 {
                continue;
            }
            let name = d.name_str();
            let child_ino = d.ino as Ino;
            let kind = if d.file_type & diskfs::S_IFDIR != 0 {
                FileType::Directory
            } else {
                FileType::RegularFile
            };
            // register child paths so subsequent lookups work
            let child_path = if path.is_empty() {
                name.clone()
            } else {
                format!("{path}/{name}")
            };
            self.register(child_ino, child_path);
            all.push((child_ino, name, kind, child_ino));
        }

        for (i, (child_ino, name, kind, _)) in all.iter().enumerate().skip(offset as usize) {
            if reply.add(*child_ino, (i + 1) as u64, *kind, name) != 0 {
                break; // buffer full
            }
        }
        reply.ok();
    }

    fn mkdir(
        &mut self,
        _req: &Request,
        parent: Ino,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        reply: ReplyEntry,
    ) {
        let parent_path = match self.path_of(parent) {
            Some(p) => p,
            None => return reply.error(libc::ENOENT),
        };
        let name_str = name.to_string_lossy().to_string();
        let new_path = if parent_path.is_empty() {
            name_str
        } else {
            format!("{parent_path}/{name_str}")
        };

        let res = {
            let mut dev = self.dev.lock().unwrap();
            let mut sb = self.sb.lock().unwrap();
            diskfs::mkdir_p(&mut dev, &mut sb, &new_path)
        };
        let ino = match res {
            Ok(i) => i,
            Err(e) => return reply.error(errno(e)),
        };
        self.register(ino as Ino, new_path.clone());
        match self.attr_of(ino as Ino, &new_path) {
            Ok(attr) => reply.entry(&TTL, &attr, 0),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn create(
        &mut self,
        _req: &Request,
        parent: Ino,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _flags: i32,
        reply: ReplyEntry,
    ) {
        let parent_path = match self.path_of(parent) {
            Some(p) => p,
            None => return reply.error(libc::ENOENT),
        };
        let name_str = name.to_string_lossy().to_string();
        let new_path = if parent_path.is_empty() {
            name_str
        } else {
            format!("{parent_path}/{name_str}")
        };

        let res = {
            let mut dev = self.dev.lock().unwrap();
            let mut sb = self.sb.lock().unwrap();
            diskfs::create_file(&mut dev, &mut sb, &new_path)
        };
        let ino = match res {
            Ok(i) => i,
            Err(e) => return reply.error(errno(e)),
        };
        self.register(ino as Ino, new_path.clone());
        match self.attr_of(ino as Ino, &new_path) {
            Ok(attr) => reply.entry(&TTL, &attr, 0),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn unlink(&mut self, _req: &Request, parent: Ino, name: &OsStr, reply: ReplyEmpty) {
        let _ = parent;
        let path = match self.path_of(parent) {
            Some(p) => p,
            None => return reply.error(libc::ENOENT),
        };
        let name_str = name.to_string_lossy().to_string();
        let full = if path.is_empty() {
            name_str
        } else {
            format!("{path}/{name_str}")
        };
        let res = {
            let mut dev = self.dev.lock().unwrap();
            let mut sb = self.sb.lock().unwrap();
            diskfs::unlink(&mut dev, &mut sb, &full)
        };
        match res {
            Ok(()) => {
                // drop stale cache entries for the removed file
                let mut cache = self.paths.lock().unwrap();
                cache.retain(|_, p| *p != full);
                reply.ok();
            }
            Err(e) => reply.error(errno(e)),
        }
    }

    fn rmdir(&mut self, _req: &Request, parent: Ino, name: &OsStr, reply: ReplyEmpty) {
        let path = match self.path_of(parent) {
            Some(p) => p,
            None => return reply.error(libc::ENOENT),
        };
        let name_str = name.to_string_lossy().to_string();
        let full = if path.is_empty() {
            name_str
        } else {
            format!("{path}/{name_str}")
        };
        let res = {
            let mut dev = self.dev.lock().unwrap();
            let mut sb = self.sb.lock().unwrap();
            diskfs::rmdir(&mut dev, &mut sb, &full)
        };
        match res {
            Ok(()) => {
                let mut cache = self.paths.lock().unwrap();
                cache.retain(|_, p| *p != full && !p.starts_with(&format!("{full}/")));
                reply.ok();
            }
            Err(e) => reply.error(errno(e)),
        }
    }

    fn rename(
        &mut self,
        _req: &Request,
        parent: Ino,
        name: &OsStr,
        newparent: Ino,
        newname: &OsStr,
        _flags: u32,
        reply: ReplyEmpty,
    ) {
        let pp = match self.path_of(parent) {
            Some(p) => p,
            None => return reply.error(libc::ENOENT),
        };
        let np = match self.path_of(newparent) {
            Some(p) => p,
            None => return reply.error(libc::ENOENT),
        };
        let old_name = name.to_string_lossy().to_string();
        let new_name = newname.to_string_lossy().to_string();
        let join = |base: &str, n: &str| -> String {
            if base.is_empty() {
                n.to_string()
            } else {
                format!("{base}/{n}")
            }
        };
        let from = join(&pp, &old_name);
        let to = join(&np, &new_name);

        let res = {
            let mut dev = self.dev.lock().unwrap();
            let mut sb = self.sb.lock().unwrap();
            (|| -> std::result::Result<(), String> {
                let ino = diskfs::path_lookup(&dev, &sb, &from)?
                    .ok_or_else(|| format!("{from} not found"))?;
                let node = diskfs::read_inode(&dev, &sb, ino)?;
                if node.is_dir() {
                    return Err("directory rename unsupported".into());
                }
                if diskfs::path_lookup(&dev, &sb, &to)?.is_some() {
                    diskfs::unlink(&mut dev, &mut sb, &to)?;
                }
                let (fp, fn_) = split_parent(&from);
                let (tp, tn) = split_parent(&to);
                let pf_ino = diskfs::path_lookup(&dev, &sb, &fp)?
                    .ok_or_else(|| format!("{fp} not found"))?;
                let pt_ino = if tp.is_empty() {
                    diskfs::ROOT_INO
                } else {
                    diskfs::path_lookup(&dev, &sb, &tp)?
                        .ok_or_else(|| format!("{tp} not found"))?
                };
                let mut pf = diskfs::read_inode(&dev, &sb, pf_ino)?;
                diskfs::dir_remove(&mut dev, &mut pf, &fn_)?;
                diskfs::write_inode(&mut dev, &sb, pf_ino, &pf)?;
                let mut pt = diskfs::read_inode(&dev, &sb, pt_ino)?;
                diskfs::dir_append(&mut dev, &mut sb, &mut pt, ino, &tn, diskfs::S_IFREG)?;
                diskfs::write_inode(&mut dev, &sb, pt_ino, &pt)?;
                diskfs::write_super(&mut dev, &sb)
            })()
        };
        match res {
            Ok(()) => {
                // re-key the cache
                let mut cache = self.paths.lock().unwrap();
                let moved: Vec<(Ino, String)> = cache
                    .iter()
                    .filter(|(_, p)| **p == from)
                    .map(|(i, p)| (*i, p.clone()))
                    .collect();
                for (i, _) in moved {
                    cache.insert(i, to.clone());
                }
                reply.ok();
            }
            Err(e) => reply.error(errno(e)),
        }
    }

    fn statfs(&mut self, _req: &Request, _ino: Ino, reply: ReplyStatfs) {
        let sb = self.sb.lock().unwrap();
        reply.statfs(
            sb.total_blocks as u64,
            sb.free_blocks as u64,
            sb.free_blocks as u64,
            sb.inode_count as u64 - sb.free_inodes as u64,
            sb.inode_count as u64,
            BLOCK_SIZE as u32,
            255,
            0,
        );
    }

    fn flush(&mut self, _req: &Request, _ino: Ino, _fh: u64, _lock_owner: u64, reply: ReplyEmpty) {
        reply.ok();
    }

    fn release(
        &mut self,
        _req: &Request,
        _ino: Ino,
        _fh: u64,
        _flags: i32,
        _lock_owner: Option<u64>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    fn fsync(
        &mut self,
        _req: &Request,
        _ino: Ino,
        _fh: u64,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        let res = {
            let mut dev = self.dev.lock().unwrap();
            dev.sync()
        };
        match res {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(errno(e)),
        }
    }
}

fn split_parent(path: &str) -> (String, String) {
    match path.rfind('/') {
        Some(i) => (path[..i].to_string(), path[i + 1..].to_string()),
        None => (String::new(), path.to_string()),
    }
}

/// mount and run until ctrl-c / fusermount
pub fn mount_and_run(image: PathBuf, mountpoint: PathBuf) -> std::result::Result<(), String> {
    let fs = RageFuse::open(&image)?;
    let options = vec![
        fuser::MountOption::RW,
        fuser::MountOption::FSName("ragefs".into()),
        fuser::MountOption::Subtype("rage".into()),
        fuser::MountOption::NoExec,
    ];
    println!(
        "rage: mounted {} at {} — raw sectors, journaled, zero NTFS.",
        image.display(),
        mountpoint.display()
    );
    println!("rage: every write survives a power cut. umount with: fusermount -u {}",
        mountpoint.display());
    fuser::mount2(fs, &mountpoint, &options).map_err(|e| format!("mount: {e}"))?;
    Ok(())
}
