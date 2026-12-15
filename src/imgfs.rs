//! RAGE phase 4 — serve a RAGEFS image as a drive letter.
//!
//! no folder passthrough, no NTFS: every read/write goes through diskfs
//! into raw sectors of the image file. writes are redo-logged into the
//! journal first, so a power cut mid-write is recoverable on next mount.

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use winfsp::filesystem::{
    DirBuffer, DirInfo, DirMarker, FileInfo, FileSystemContext, OpenFileInfo, VolumeInfo,
    WideNameInfo,
};
use winfsp::{FspError, Result, U16CStr};

use crate::diskfs::{self, BlockDev, Dirent, Inode, Superblock, BLOCK_SIZE};

const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
const FILE_ATTRIBUTE_READONLY: u32 = 0x01;
const FILE_ATTRIBUTE_ARCHIVE: u32 = 0x20;
const FILE_DIRECTORY_FILE: u32 = 0x01;

const ST_OBJECT_NAME_NOT_FOUND: i32 = 0xC0000034u32 as i32;
const ST_ACCESS_DENIED: i32 = 0xC0000022u32 as i32;
const ST_NOT_A_DIRECTORY: i32 = 0xC0000103u32 as i32;
const ST_IS_A_DIRECTORY: i32 = 0xC00000BAu32 as i32;
const ST_INVALID_DEVICE_REQUEST: i32 = 0xC0000010u32 as i32;

fn st(code: i32) -> FspError {
    FspError::NTSTATUS(code)
}

const EPOCH_DIFF: u128 = 116_444_736_000_000_000;

fn filetime_secs(secs: u64) -> u64 {
    (EPOCH_DIFF + (secs as u128) * 10_000_000) as u64
}

fn now_filetime() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    filetime_secs(d)
}

/// convert WinFSP path `\a\b\c.txt` → `a/b/c.txt`
fn win_path(p: &U16CStr) -> String {
    p.to_string_lossy().replace('\\', "/").trim_start_matches('/').to_string()
}

struct ImgInner {
    dev: BlockDev,
    sb: Superblock,
}

/// the filesystem context: everything behind one mutex
pub struct ImgFs {
    inner: Mutex<ImgInner>,
}

/// an open handle — we track path + ino, diskfs is stateless per-op
pub struct ImgFile {
    path: String,
    ino: u32,
    is_dir: bool,
    delete_on_close: AtomicBool,
    dir_buffer: DirBuffer,
}

impl ImgFile {
    fn new(path: String, ino: u32, is_dir: bool) -> Self {
        ImgFile {
            path,
            ino,
            is_dir,
            delete_on_close: AtomicBool::new(false),
            dir_buffer: DirBuffer::new(),
        }
    }
}

impl ImgFs {
    pub fn open(image: &PathBuf) -> std::result::Result<ImgFs, String> {
        let mut dev = BlockDev::open(image)?;
        let mut sb = diskfs::read_super(&mut dev)?;

        // crash recovery: replay committed-but-unapplied journal entries
        if sb.state == 1 {
            let n = diskfs::journal_replay(&mut dev, &mut sb)?;
            eprintln!("[rage] journal replay applied {n} block(s) after crash");
        }
        sb.mount_count += 1;
        sb.last_mount = diskfs::now();
        diskfs::write_super(&mut dev, &sb)?;
        dev.sync()?;

        Ok(ImgFs {
            inner: Mutex::new(ImgInner { dev, sb }),
        })
    }

    /// run a mutating op inside a journal transaction:
    /// defer all block writes → log them → apply → commit marker → mark clean
    fn tx<T>(&self, f: impl FnOnce(&mut BlockDev, &mut Superblock) -> std::result::Result<T, String>)
        -> std::result::Result<T, FspError>
    {
        let mut guard = self.inner.lock().unwrap();
        let ImgInner { dev, sb } = &mut *guard;

        // begin: defer writes, mark dirty
        dev.begin_wal();
        sb.state = 1;
        diskfs::write_super(dev, sb).map_err(|e| io_status(&e))?;

        let result = f(dev, sb);

        match result {
            Ok(v) => {
                // commit: journal first (redo log), then apply, then clean
                match dev.wal_commit(sb) {
                    Ok(()) => Ok(v),
                    Err(e) => {
                        dev.wal_abort();
                        sb.state = 0;
                        let _ = diskfs::write_super(dev, sb);
                        Err(st(ST_ACCESS_DENIED)).map_err(|e2: FspError| {
                            let _ = e;
                            e2
                        })
                    }
                }
            }
            Err(msg) => {
                // op failed → throw away deferred writes, nothing happened
                dev.wal_abort();
                sb.state = 0;
                let _ = diskfs::write_super(dev, sb);
                Err(io_status(&msg))
            }
        }
    }
}

/// map a diskfs error string to an NTSTATUS
fn io_status(msg: &str) -> FspError {
    if msg.contains("not found") || msg.contains("does not exist") || msg.contains("no recorded") {
        st(ST_OBJECT_NAME_NOT_FOUND)
    } else if msg.contains("denied") || msg.contains("read-only") {
        st(ST_ACCESS_DENIED)
    } else if msg.contains("not a directory") {
        st(ST_NOT_A_DIRECTORY)
    } else if msg.contains("is a directory") || msg.contains("directory not empty") {
        st(ST_IS_A_DIRECTORY)
    } else if msg.contains("already exists") {
        st(ST_ACCESS_DENIED)
    } else {
        st(ST_INVALID_DEVICE_REQUEST)
    }
}

fn fill_from_inode(node: &Inode, fi: &mut FileInfo) {
    fi.file_attributes = if node.is_dir() {
        FILE_ATTRIBUTE_DIRECTORY
    } else if node.mode & diskfs::S_IFREG != 0 {
        FILE_ATTRIBUTE_NORMAL
    } else {
        FILE_ATTRIBUTE_NORMAL
    };
    fi.file_size = node.size;
    fi.allocation_size = node.blocks as u64 * BLOCK_SIZE as u64;
    fi.creation_time = filetime_secs(node.ctime);
    fi.last_access_time = filetime_secs(node.atime);
    fi.last_write_time = filetime_secs(node.mtime);
    fi.change_time = filetime_secs(node.ctime);
    fi.index_number = node as *const _ as u64; // unique-ish per read
    fi.hard_links = 0;
    fi.ea_size = 0;
    fi.reparse_tag = 0;
}

fn attrs_of(node: &Inode) -> u32 {
    if node.is_dir() {
        FILE_ATTRIBUTE_DIRECTORY
    } else {
        FILE_ATTRIBUTE_NORMAL
    }
}

impl FileSystemContext for ImgFs {
    type FileContext = ImgFile;

    fn get_security_by_name(
        &self,
        file_name: &U16CStr,
        _sd: Option<&mut [c_void]>,
        _rp: impl FnOnce(&U16CStr) -> Option<winfsp::filesystem::FileSecurity>,
    ) -> Result<winfsp::filesystem::FileSecurity> {
        let path = win_path(file_name);
        let mut guard = self.inner.lock().unwrap();
        let ImgInner { dev, sb } = &mut *guard;
        let ino = diskfs::path_lookup(dev, sb, &path)
            .map_err(|e| io_status(&e))?
            .ok_or_else(|| st(ST_OBJECT_NAME_NOT_FOUND))?;
        let node = diskfs::read_inode(dev, sb, ino).map_err(|e| io_status(&e))?;
        Ok(winfsp::filesystem::FileSecurity {
            reparse: false,
            sz_security_descriptor: 0,
            attributes: attrs_of(&node),
        })
    }

    fn open(
        &self,
        file_name: &U16CStr,
        _create_options: u32,
        _granted_access: u32,
        file_info: &mut OpenFileInfo,
    ) -> Result<Self::FileContext> {
        let path = win_path(file_name);
        let mut guard = self.inner.lock().unwrap();
        let ImgInner { dev, sb } = &mut *guard;
        let ino = diskfs::path_lookup(dev, sb, &path)
            .map_err(|e| io_status(&e))?
            .ok_or_else(|| st(ST_OBJECT_NAME_NOT_FOUND))?;
        let node = diskfs::read_inode(dev, sb, ino).map_err(|e| io_status(&e))?;
        fill_from_inode(&node, file_info.as_mut());
        Ok(ImgFile::new(path, ino, node.is_dir()))
    }

    fn create(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        _granted_access: u32,
        _file_attributes: u32,
        _sd: Option<&[c_void]>,
        _alloc: u64,
        _extra: Option<&[u8]>,
        _is_reparse: bool,
        file_info: &mut OpenFileInfo,
    ) -> Result<Self::FileContext> {
        let path = win_path(file_name);
        let wants_dir = create_options & FILE_DIRECTORY_FILE != 0;

        let ino = self.tx(|dev, sb| {
            if wants_dir {
                diskfs::mkdir_p(dev, sb, &path)
            } else {
                diskfs::create_file(dev, sb, &path)
            }
        })?;

        let mut guard = self.inner.lock().unwrap();
        let ImgInner { dev, sb } = &mut *guard;
        let node = diskfs::read_inode(dev, sb, ino).map_err(|e| io_status(&e))?;
        fill_from_inode(&node, file_info.as_mut());
        Ok(ImgFile::new(path, ino, node.is_dir()))
    }

    fn close(&self, context: Self::FileContext) {
        if context.delete_on_close.load(Ordering::SeqCst) {
            let path = context.path.clone();
            let is_dir = context.is_dir;
            let _ = self.tx(move |dev, sb| {
                if is_dir {
                    diskfs::rmdir(dev, sb, &path)
                } else {
                    diskfs::unlink(dev, sb, &path)
                }
            });
        }
    }

    fn cleanup(&self, context: &Self::FileContext, _fn: Option<&U16CStr>, flags: u32) {
        if flags & 0x1 != 0 {
            context.delete_on_close.store(true, Ordering::SeqCst);
        }
    }

    fn get_file_info(&self, context: &Self::FileContext, file_info: &mut FileInfo) -> Result<()> {
        let mut guard = self.inner.lock().unwrap();
        let ImgInner { dev, sb } = &mut *guard;
        let node = diskfs::read_inode(dev, sb, context.ino)
            .map_err(|e| io_status(&e))?;
        fill_from_inode(&node, file_info);
        Ok(())
    }

    fn read(&self, context: &Self::FileContext, buffer: &mut [u8], offset: u64) -> Result<u32> {
        if context.is_dir {
            return Err(st(ST_IS_A_DIRECTORY));
        }
        let mut guard = self.inner.lock().unwrap();
        let ImgInner { dev, sb } = &mut *guard;
        let node = diskfs::read_inode(dev, sb, context.ino)
            .map_err(|e| io_status(&e))?;
        eprintln!("[rage] read ino={} off={} nodesize={}", context.ino, offset, node.size);
        let n = diskfs::file_read(dev, &node, offset, buffer).map_err(|e| io_status(&e))?;
        Ok(n as u32)
    }

    fn write(
        &self,
        context: &Self::FileContext,
        buffer: &[u8],
        offset: u64,
        write_to_eof: bool,
        _constrained: bool,
        file_info: &mut FileInfo,
    ) -> Result<u32> {
        if context.is_dir {
            return Err(st(ST_IS_A_DIRECTORY));
        }
        let ino = context.ino;
        let pos = if write_to_eof {
            // need current size
            let mut guard = self.inner.lock().unwrap();
        let ImgInner { dev, sb } = &mut *guard;
            let node = diskfs::read_inode(dev, sb, ino).map_err(|e| io_status(&e))?;
            node.size
        } else {
            offset
        };
        eprintln!("[rage] write ino={} off={} len={}", context.ino, pos, buffer.len());
        let buf = buffer.to_vec();

        self.tx(move |dev, sb| {
            let mut node = diskfs::read_inode(dev, sb, ino)?;
            let n = diskfs::file_write(dev, sb, &mut node, pos, &buf)?;
            diskfs::write_inode(dev, sb, ino, &node)?;
            eprintln!("[rage] write done size={} blocks={}", node.size, node.blocks);
            Ok(n)
        })?;

        let mut guard = self.inner.lock().unwrap();
        let ImgInner { dev, sb } = &mut *guard;
        let node = diskfs::read_inode(dev, sb, ino).map_err(|e| io_status(&e))?;
        fill_from_inode(&node, file_info);
        Ok(buffer.len() as u32)
    }

    fn overwrite(
        &self,
        context: &Self::FileContext,
        _attrs: u32,
        _replace: bool,
        allocation_size: u64,
        _extra: Option<&[u8]>,
        file_info: &mut FileInfo,
    ) -> Result<()> {
        if context.is_dir {
            return Err(st(ST_IS_A_DIRECTORY));
        }
        eprintln!("[rage] overwrite ino={}", context.ino);
        let ino = context.ino;
        self.tx(move |dev, sb| {
            let mut node = diskfs::read_inode(dev, sb, ino)?;
            // overwrite = fresh file: size resets to 0, content rewritten by the
            // following write(s). truncating to allocation_size here leaves stale
            // bytes from the previous version visible at the tail.
            diskfs::file_truncate(dev, sb, &mut node, 0)?;
            node.blocks = 0;
            node.direct = [0; diskfs::N_DIRECT];
            node.indirect = 0;
            diskfs::write_inode(dev, sb, ino, &node)?;
            eprintln!("[rage] overwrite done size={} blocks={}", node.size, node.blocks);
            Ok(())
        })?;
        let mut guard = self.inner.lock().unwrap();
        let ImgInner { dev, sb } = &mut *guard;
        let node = diskfs::read_inode(dev, sb, ino).map_err(|e| io_status(&e))?;
        fill_from_inode(&node, file_info);
        Ok(())
    }

    fn set_file_size(
        &self,
        context: &Self::FileContext,
        new_size: u64,
        _set_alloc: bool,
        file_info: &mut FileInfo,
    ) -> Result<()> {
        if context.is_dir {
            return Err(st(ST_IS_A_DIRECTORY));
        }
        eprintln!("[rage] set_file_size ino={} size={}", context.ino, new_size);
        let ino = context.ino;
        self.tx(move |dev, sb| {
            let mut node = diskfs::read_inode(dev, sb, ino)?;
            diskfs::file_truncate(dev, sb, &mut node, new_size)?;
            diskfs::write_inode(dev, sb, ino, &node)?;
            eprintln!("[rage] overwrite done size={} blocks={}", node.size, node.blocks);
            Ok(())
        })?;
        let mut guard = self.inner.lock().unwrap();
        let ImgInner { dev, sb } = &mut *guard;
        let node = diskfs::read_inode(dev, sb, ino).map_err(|e| io_status(&e))?;
        fill_from_inode(&node, file_info);
        Ok(())
    }

    fn flush(&self, _ctx: Option<&Self::FileContext>, _fi: &mut FileInfo) -> Result<()> {
        Ok(()) // every write already committed through the journal
    }

    fn read_directory(
        &self,
        context: &Self::FileContext,
        _pattern: Option<&U16CStr>,
        marker: DirMarker,
        buffer: &mut [u8],
    ) -> Result<u32> {
        if !context.is_dir {
            return Err(st(ST_NOT_A_DIRECTORY));
        }
        let first = marker.is_none();
        if first {
            let lock = context.dir_buffer.acquire(true, None)?;
            let mut guard = self.inner.lock().unwrap();
        let ImgInner { dev, sb } = &mut *guard;
            let node = diskfs::read_inode(dev, sb, context.ino)
                .map_err(|e| io_status(&e))?;
            let entries = diskfs::dir_read(dev, &node).map_err(|e| io_status(&e))?;
            drop(guard);

            for d in entries {
                let name = d.name_str();
                let mut di: DirInfo<255> = DirInfo::new();
                di.set_name(&name).map_err(FspError::from)?;
                let fi = di.file_info_mut();
                if name == "." || name == ".." {
                    fi.file_attributes = FILE_ATTRIBUTE_DIRECTORY;
                    fi.file_size = 0;
                    fi.allocation_size = 0;
                    fi.creation_time = now_filetime();
                    fi.last_write_time = fi.creation_time;
                    fi.change_time = fi.creation_time;
                } else {
                    let mut guard = self.inner.lock().unwrap();
        let ImgInner { dev, sb } = &mut *guard;
                    match diskfs::read_inode(dev, sb, d.ino) {
                        Ok(child) => fill_from_inode(&child, fi),
                        Err(_) => continue,
                    }
                }
                fi.hard_links = 0;
                fi.ea_size = 0;
                fi.reparse_tag = 0;
                if lock.write(&mut di).is_err() {
                    break;
                }
            }
            drop(lock);
        }
        Ok(context.dir_buffer.read(marker, buffer))
    }

    fn rename(
        &self,
        _ctx: &Self::FileContext,
        file_name: &U16CStr,
        new_file_name: &U16CStr,
        replace: bool,
    ) -> Result<()> {
        let from = win_path(file_name);
        let to = win_path(new_file_name);
        if from.is_empty() || to.is_empty() {
            return Err(st(ST_ACCESS_DENIED));
        }
        self.tx(move |dev, sb| {
            let ino = diskfs::path_lookup(dev, sb, &from)?
                .ok_or_else(|| format!("{from} not found"))?;
            let node = diskfs::read_inode(dev, sb, ino)?;
            if node.is_dir() {
                return Err("directory rename not supported".into());
            }
            // target must not exist unless replace
            if diskfs::path_lookup(dev, sb, &to)?.is_some() {
                if !replace {
                    return Err(format!("{to} already exists"));
                }
                diskfs::unlink(dev, sb, &to)?;
            }
            let (from_parent, from_name) = split_parent(&from);
            let (to_parent, to_name) = split_parent(&to);
            let p_from = diskfs::path_lookup(dev, sb, &from_parent)?
                .ok_or_else(|| format!("{from_parent} not found"))?;
            let p_to = if to_parent.is_empty() {
                diskfs::ROOT_INO
            } else {
                diskfs::path_lookup(dev, sb, &to_parent)?
                    .ok_or_else(|| format!("{to_parent} not found"))?
            };
            let mut pf = diskfs::read_inode(dev, sb, p_from)?;
            diskfs::dir_remove(dev, &mut pf, &from_name)?;
            diskfs::write_inode(dev, sb, p_from, &pf)?;
            let mut pt = diskfs::read_inode(dev, sb, p_to)?;
            diskfs::dir_append(dev, sb, &mut pt, ino, &to_name, diskfs::S_IFREG)?;
            diskfs::write_inode(dev, sb, p_to, &pt)?;
            Ok(())
        })
    }

    fn set_delete(&self, context: &Self::FileContext, _fn: &U16CStr, _del: bool) -> Result<()> {
        context.delete_on_close.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn get_volume_info(&self, out: &mut VolumeInfo) -> Result<()> {
        let mut guard = self.inner.lock().unwrap();
        let ImgInner { dev, sb } = &mut *guard;
        out.total_size = sb.total_blocks * BLOCK_SIZE as u64;
        out.free_size = sb.free_blocks * BLOCK_SIZE as u64;
        out.set_volume_label("RAGEFS");
        Ok(())
    }
}

fn split_parent(path: &str) -> (String, String) {
    match path.rfind('/') {
        Some(i) => (path[..i].to_string(), path[i + 1..].to_string()),
        None => (String::new(), path.to_string()),
    }
}

/// mount a RAGEFS image as a drive letter, run until ctrl-c
pub fn mount_image_and_run(image: PathBuf, drive: Option<String>) -> std::result::Result<(), String> {
    winfsp::winfsp_init_or_die();

    let fs = ImgFs::open(&image)?;
    let params = crate::fs::volume_params();
    let mut host = winfsp::host::FileSystemHost::new(params, fs)
        .map_err(|e| format!("host create: {e:?}"))?;

    match drive {
        Some(d) if !d.is_empty() => host
            .mount(d.as_str())
            .map_err(|e| format!("mount {d}: {e:?}"))?,
        _ => {
            let mp = winfsp::host::MountPoint::NextFreeDrive;
            host.mount(mp).map_err(|e| format!("mount: {e:?}"))?;
        }
    }

    winfsp::host::FileSystemHost::<ImgFs>::start(&mut host)
        .map_err(|e| format!("start: {e:?}"))?;

    println!("rage: mounted {} — raw sectors, journal-logged, zero NTFS.", image.display());
    println!("rage: every write survives a power cut. ctrl-c to unmount.");

    crate::watch::wait_for_ctrlc();

    host.unmount();
    host.stop();
    println!("rage: unmounted — journal is clean.");
    Ok(())
}
