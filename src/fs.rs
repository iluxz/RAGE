//! RAGE phase 2 — a real WinFSP filesystem.
//!
//! `rage mount <dir>` presents a directory as a drive letter.
//! every file close after a write snapshots into the RAGE store.
//! windows can roll back C: all it wants — the history lives in .rage.

use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use winfsp::filesystem::{
    DirBuffer, DirInfo, DirMarker, FileInfo, FileSystemContext, OpenFileInfo, VolumeInfo,
    WideNameInfo,
};
use winfsp::host::{FileSystemHost, VolumeParams};
use winfsp::{FspError, Result, U16CStr};

use crate::store::Store;

// raw NTSTATUS values (windows crate doesn't export all of these)
const ST_OBJECT_NAME_NOT_FOUND: i32 = 0xC0000034u32 as i32;
const ST_ACCESS_DENIED: i32 = 0xC0000022u32 as i32;
const ST_NOT_A_DIRECTORY: i32 = 0xC0000103u32 as i32;
const ST_IS_A_DIRECTORY: i32 = 0xC00000BAu32 as i32;

fn st(code: i32) -> FspError {
    FspError::NTSTATUS(code)
}

const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
const FILE_ATTRIBUTE_READONLY: u32 = 0x01;
const FILE_ATTRIBUTE_ARCHIVE: u32 = 0x20;
const FILE_DIRECTORY_FILE: u32 = 0x01; // NOT 0x40 — that's FILE_NON_DIRECTORY_FILE

/// one FILETIME unit = 100ns since 1601-01-01
const EPOCH_DIFF: u128 = 116_444_736_000_000_000;

fn filetime(t: SystemTime) -> u64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => (EPOCH_DIFF + d.as_nanos() / 100) as u64,
        Err(_) => 0,
    }
}

/// resolve a WinFSP path (`\dir\file`) against the backing root
fn resolve(root: &Path, name: &U16CStr) -> PathBuf {
    let lossy = name.to_string_lossy();
    let trimmed = lossy.trim_start_matches('\\');
    if trimmed.is_empty() {
        root.to_path_buf()
    } else {
        root.join(trimmed.replace('\\', "/"))
    }
}

/// relative key used in the store index
fn rel_key(root: &Path, full: &Path) -> String {
    full.strip_prefix(root)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| full.to_string_lossy().replace('\\', "/"))
}

fn fill_info(path: &Path, fi: &mut FileInfo) -> Result<()> {
    let meta = fs::metadata(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => st(ST_OBJECT_NAME_NOT_FOUND),
        std::io::ErrorKind::PermissionDenied => st(ST_ACCESS_DENIED),
        _ => FspError::from(e),
    })?;
    let created = meta.created().ok().map(filetime).unwrap_or(0);
    let modified = meta.modified().ok().map(filetime).unwrap_or(0);
    fi.file_attributes = if meta.is_dir() {
        FILE_ATTRIBUTE_DIRECTORY
    } else {
        FILE_ATTRIBUTE_NORMAL
    };
    fi.file_size = if meta.is_dir() { 0 } else { meta.len() };
    fi.allocation_size = fi.file_size;
    fi.creation_time = created;
    fi.last_access_time = created;
    fi.last_write_time = modified;
    fi.change_time = modified;
    fi.index_number = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        path.hash(&mut h);
        h.finish()
    };
    fi.hard_links = 0;
    fi.ea_size = 0;
    fi.reparse_tag = 0;
    Ok(())
}

/// a path inside the virtual `.history` namespace
#[derive(Debug, Clone, PartialEq)]
pub enum VKind {
    /// `R:\.history` — every file that has versions
    HistRoot,
    /// `R:\.history\<file>` — directory of versions
    HistFile(String),
    /// `R:\.history\<file>\v<n>` — one read-only snapshot
    HistVer(String, usize),
    /// a real file on disk
    Real,
}

/// parse a rel path into the history namespace, if it is one
fn parse_history(rel: &str) -> VKind {
    if rel == ".history" {
        return VKind::HistRoot;
    }
    let Some(rest) = rel.strip_prefix(".history/") else {
        return VKind::Real;
    };
    if let Some((file, ver)) = rest.rsplit_once('/') {
        if let Some(n) = ver.strip_prefix('v') {
            if let Ok(i) = n.parse::<usize>() {
                return VKind::HistVer(file.to_string(), i);
            }
        }
        return VKind::Real;
    }
    VKind::HistFile(rest.to_string())
}

/// an open file or directory handle
///
/// phase 2 fix: we never hold an OS handle between operations.
/// every read/write opens, does its thing, and drops immediately —
/// so no other process ever sees "file in use by another process".
pub struct OpenFile {
    full: PathBuf,
    rel: String,
    is_dir: bool,
    dir_buffer: DirBuffer,
    dirty: AtomicBool,
    delete_on_close: AtomicBool,
    vk: VKind,
}

/// fill file info for a virtual `.history` path
fn fill_virtual_info(fs: &RageFs, ctx: &OpenFile, fi: &mut FileInfo) -> Result<()> {
    fi.creation_time = now_filetime();
    fi.last_access_time = fi.creation_time;
    fi.last_write_time = fi.creation_time;
    fi.change_time = fi.creation_time;
    fi.hard_links = 0;
    fi.ea_size = 0;
    fi.reparse_tag = 0;
    fi.index_number = 0x1A6E_0000_0000_0000; // marker: this is virtual

    match &ctx.vk {
        VKind::HistRoot | VKind::HistFile(_) => {
            fi.file_attributes = FILE_ATTRIBUTE_DIRECTORY;
            fi.file_size = 0;
            fi.allocation_size = 0;
        }
        VKind::HistVer(file, idx) => {
            let store = fs.store.lock().unwrap();
            let versions = store.history(file).unwrap_or_default();
            let v = versions.get(*idx);
            fi.file_attributes = FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_ARCHIVE;
            fi.file_size = v.map(|v| v.size).unwrap_or(0);
            fi.allocation_size = fi.file_size;
            if let Some(v) = v {
                fi.last_write_time = filetime_secs(v.time);
                fi.change_time = fi.last_write_time;
            }
        }
        VKind::Real => unreachable!(),
    }
    Ok(())
}

fn now_filetime() -> u64 {
    filetime(SystemTime::now())
}

fn filetime_secs(secs: u64) -> u64 {
    (EPOCH_DIFF + (secs as u128) * 10_000_000) as u64
}

fn io_to_fsp(e: std::io::Error) -> FspError {    match e.kind() {
        std::io::ErrorKind::NotFound => st(ST_OBJECT_NAME_NOT_FOUND),
        std::io::ErrorKind::PermissionDenied => st(ST_ACCESS_DENIED),
        std::io::ErrorKind::Other if e.raw_os_error() == Some(267) => st(ST_NOT_A_DIRECTORY),
        _ => FspError::from(e),
    }
}

pub struct RageFs {
    root: PathBuf,
    store: Mutex<Store>,
}

impl RageFs {
    pub fn new(root: PathBuf, store: Store) -> Self {
        Self {
            root,
            store: Mutex::new(store),
        }
    }
}

impl FileSystemContext for RageFs {
    type FileContext = OpenFile;

    fn get_security_by_name(
        &self,
        file_name: &U16CStr,
        _security_descriptor: Option<&mut [c_void]>,
        _reparse_point_resolver: impl FnOnce(&U16CStr) -> Option<winfsp::filesystem::FileSecurity>,
    ) -> Result<winfsp::filesystem::FileSecurity> {
        let path = resolve(&self.root, file_name);
        // never let anything touch the store through the drive
        if path.to_string_lossy().contains(".rage") || path.to_string_lossy().contains(".lux") {
            return Err(st(ST_ACCESS_DENIED));
        }
        // virtual history namespace doesn't exist on disk
        let rel = rel_key(&self.root, &path);
        let vk = parse_history(&rel);
        if vk != VKind::Real {
            let attrs = if matches!(vk, VKind::HistVer(..)) {
                FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_ARCHIVE
            } else {
                FILE_ATTRIBUTE_DIRECTORY
            };
            return Ok(winfsp::filesystem::FileSecurity {
                reparse: false,
                sz_security_descriptor: 0,
                attributes: attrs,
            });
        }
        let attrs = if path.is_dir() {
            FILE_ATTRIBUTE_DIRECTORY
        } else if path.exists() {
            FILE_ATTRIBUTE_NORMAL
        } else {
            return Err(st(ST_OBJECT_NAME_NOT_FOUND));
        };
        Ok(winfsp::filesystem::FileSecurity {
            reparse: false,
            sz_security_descriptor: 0,
            attributes: attrs,
        })
    }

    fn open(
        &self,
        file_name: &U16CStr,
        _create_options: u32,
        _granted_access: u32,
        file_info: &mut OpenFileInfo,
    ) -> Result<Self::FileContext> {
        let path = resolve(&self.root, file_name);
        if path.to_string_lossy().contains(".rage") || path.to_string_lossy().contains(".lux") {
            return Err(st(ST_ACCESS_DENIED));
        }
        let rel = rel_key(&self.root, &path);
        let vk = parse_history(&rel);

        // virtual history namespace — no disk file exists
        if vk != VKind::Real {
            let is_dir = !matches!(vk, VKind::HistVer(..));
            let ctx = OpenFile {
                full: path.clone(),
                rel,
                is_dir,
                dir_buffer: DirBuffer::new(),
                dirty: AtomicBool::new(false),
                delete_on_close: AtomicBool::new(false),
                vk,
            };
            fill_virtual_info(self, &ctx, file_info.as_mut())?;
            return Ok(ctx);
        }

        let meta = fs::metadata(&path).map_err(io_to_fsp)?;
        let is_dir = meta.is_dir();
        let ctx = OpenFile {
            full: path.clone(),
            rel,
            is_dir,
            dir_buffer: DirBuffer::new(),
            dirty: AtomicBool::new(false),
            delete_on_close: AtomicBool::new(false),
            vk: VKind::Real,
        };
        fill_info(&path, file_info.as_mut())?;
        Ok(ctx)
    }

    fn create(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        _granted_access: u32,
        file_attributes: u32,
        _security_descriptor: Option<&[c_void]>,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        _extra_buffer_is_reparse_point: bool,
        file_info: &mut OpenFileInfo,
    ) -> Result<Self::FileContext> {
        let path = resolve(&self.root, file_name);
        if path.to_string_lossy().contains(".rage") || path.to_string_lossy().contains(".lux") {
            return Err(st(ST_ACCESS_DENIED));
        }
        let rel = rel_key(&self.root, &path);
        if parse_history(&rel) != VKind::Real {
            return Err(st(ST_ACCESS_DENIED)); // no creating files in history
        }
        let wants_dir = create_options & FILE_DIRECTORY_FILE != 0;
        if wants_dir {
            fs::create_dir_all(&path).map_err(io_to_fsp)?;
        } else {
            if path.exists() && path.is_dir() {
                return Err(st(ST_IS_A_DIRECTORY));
            }
            if let Some(p) = path.parent() {
                fs::create_dir_all(p).map_err(io_to_fsp)?;
            }
            File::create(&path).map_err(io_to_fsp)?;
            let _ = file_attributes;
        }
        let ctx = OpenFile {
            full: path.clone(),
            rel,
            is_dir: wants_dir,
            dir_buffer: DirBuffer::new(),
            dirty: AtomicBool::new(false),
            delete_on_close: AtomicBool::new(false),
            vk: VKind::Real,
        };
        fill_info(&path, file_info.as_mut())?;
        Ok(ctx)
    }

    fn close(&self, context: Self::FileContext) {
        if context.delete_on_close.load(Ordering::SeqCst) {
            let _ = fs::remove_file(&context.full);
            return;
        }

        // THE POINT OF RAGE: every modified file keeps its history
        if context.dirty.load(Ordering::SeqCst) && !context.is_dir {
            if let Ok(mut store) = self.store.lock() {
                let _ = store.snapshot_file(&self.root, Path::new(&context.rel));
            }
        }
    }

    fn cleanup(
        &self,
        context: &Self::FileContext,
        _file_name: Option<&U16CStr>,
        flags: u32,
    ) {
        // FSP_FSCTL_CLEANUP_DELETE = 0x00000001
        if flags & 0x1 != 0 {
            context.delete_on_close.store(true, Ordering::SeqCst);
        }
    }

    fn get_file_info(&self, context: &Self::FileContext, file_info: &mut FileInfo) -> Result<()> {
        if context.vk != VKind::Real {
            return fill_virtual_info(self, context, file_info);
        }
        fill_info(&context.full, file_info)
    }

    fn read(
        &self,
        context: &Self::FileContext,
        buffer: &mut [u8],
        offset: u64,
    ) -> Result<u32> {
        if context.is_dir {
            return Err(st(ST_IS_A_DIRECTORY));
        }
        // serving a historical snapshot from the store
        if let VKind::HistVer(file, idx) = &context.vk {
            let store = self.store.lock().unwrap();
            let versions = store.history(file).map_err(|e| st(ST_OBJECT_NAME_NOT_FOUND))?;
            let v = versions
                .get(*idx)
                .ok_or_else(|| st(ST_OBJECT_NAME_NOT_FOUND))?;
            let data = store.read_object(&v.id).map_err(|e| st(ST_OBJECT_NAME_NOT_FOUND))?;
            let start = offset as usize;
            if start >= data.len() {
                return Ok(0);
            }
            let end = std::cmp::min(start + buffer.len(), data.len());
            buffer[..end - start].copy_from_slice(&data[start..end]);
            return Ok((end - start) as u32);
        }
        // open → read → drop immediately, never hold a handle
        let mut f = File::open(&context.full).map_err(io_to_fsp)?;
        f.seek(SeekFrom::Start(offset)).map_err(io_to_fsp)?;
        let n = f.read(buffer).map_err(io_to_fsp)?;
        Ok(n as u32)
    }

    fn write(
        &self,
        context: &Self::FileContext,
        buffer: &[u8],
        offset: u64,
        write_to_eof: bool,
        _constrained_io: bool,
        file_info: &mut FileInfo,
    ) -> Result<u32> {
        if context.is_dir {
            return Err(st(ST_IS_A_DIRECTORY));
        }
        if context.vk != VKind::Real {
            return Err(st(ST_ACCESS_DENIED)); // history is read-only
        }
        let n = {
            let mut f = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&context.full)
                .map_err(io_to_fsp)?;
            let pos = if write_to_eof {
                f.seek(SeekFrom::End(0)).map_err(io_to_fsp)?
            } else {
                offset
            };
            f.seek(SeekFrom::Start(pos)).map_err(io_to_fsp)?;
            f.write(buffer).map_err(io_to_fsp)?
        };
        context.dirty.store(true, Ordering::SeqCst);
        fill_info(&context.full, file_info)?;
        Ok(n as u32)
    }

    fn overwrite(
        &self,
        context: &Self::FileContext,
        _file_attributes: u32,
        _replace_file_attributes: bool,
        allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        file_info: &mut FileInfo,
    ) -> Result<()> {
        if context.is_dir {
            return Err(st(ST_IS_A_DIRECTORY));
        }
        {
            let mut f = OpenOptions::new()
                .write(true)
                .open(&context.full)
                .map_err(io_to_fsp)?;
            f.set_len(allocation_size).map_err(io_to_fsp)?;
        }
        context.dirty.store(true, Ordering::SeqCst);
        fill_info(&context.full, file_info)
    }

    fn set_file_size(
        &self,
        context: &Self::FileContext,
        new_size: u64,
        _set_allocation_size: bool,
        file_info: &mut FileInfo,
    ) -> Result<()> {
        if context.is_dir {
            return Err(st(ST_IS_A_DIRECTORY));
        }
        {
            let f = OpenOptions::new()
                .write(true)
                .open(&context.full)
                .map_err(io_to_fsp)?;
            f.set_len(new_size).map_err(io_to_fsp)?;
        }
        context.dirty.store(true, Ordering::SeqCst);
        fill_info(&context.full, file_info)
    }

    fn flush(
        &self,
        context: Option<&Self::FileContext>,
        file_info: &mut FileInfo,
    ) -> Result<()> {
        // no held handles to sync — every write already hit the OS
        if let Some(ctx) = context {
            fill_info(&ctx.full, file_info)?;
        }
        Ok(())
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
        // only fill the buffer on the first call of an enumeration;
        // later calls just read from what we already filled
        if first {
            let lock = context.dir_buffer.acquire(true, None)?;
            // virtual history namespace
            match &context.vk {
                VKind::HistRoot => {
                    // every tracked file that has versions
                    let store = self.store.lock().unwrap();
                    for f in store.tracked_files() {
                        let mut di: DirInfo<255> = DirInfo::new();
                        di.set_name(&f).map_err(FspError::from)?;
                        let fi = di.file_info_mut();
                        fi.file_attributes = FILE_ATTRIBUTE_DIRECTORY;
                        fi.file_size = 0;
                        fi.allocation_size = 0;
                        fi.creation_time = now_filetime();
                        fi.last_write_time = fi.creation_time;
                        fi.change_time = fi.creation_time;
                        if lock.write(&mut di).is_err() {
                            break;
                        }
                    }
                }
                VKind::HistFile(file) => {
                    // v0 .. vN-1, oldest first
                    let store = self.store.lock().unwrap();
                    let n = store.history(file).unwrap_or_default().len();
                    for i in 0..n {
                        let mut di: DirInfo<255> = DirInfo::new();
                        di.set_name(format!("v{i}")).map_err(FspError::from)?;
                        let fi = di.file_info_mut();
                        fi.file_attributes = FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_ARCHIVE;
                        let versions = store.history(file).unwrap_or_default();
                        fi.file_size = versions.get(i).map(|v| v.size).unwrap_or(0);
                        fi.allocation_size = fi.file_size;
                        fi.creation_time = now_filetime();
                        fi.last_write_time = versions
                            .get(i)
                            .map(|v| filetime_secs(v.time))
                            .unwrap_or(fi.creation_time);
                        fi.change_time = fi.last_write_time;
                        if lock.write(&mut di).is_err() {
                            break;
                        }
                    }
                }
                VKind::HistVer(..) => {} // snapshots have no children
                VKind::Real => {
                    let mut entries = dir_entries(&context.full);
                    // `.history` only exists at the mount root
                    if context.full == self.root {
                        entries.push((".history".to_string(), context.full.join(".history")));
                    }
                    for (name, path) in entries {
                        let mut di: DirInfo<255> = DirInfo::new();
                        di.set_name(&name).map_err(FspError::from)?;
                        let fi = di.file_info_mut();
                        if name == ".history" {
                            fi.file_attributes = FILE_ATTRIBUTE_DIRECTORY;
                            fi.file_size = 0;
                            fi.allocation_size = 0;
                            fi.creation_time = now_filetime();
                            fi.last_write_time = fi.creation_time;
                            fi.change_time = fi.creation_time;
                        } else {
                            fill_info(&path, fi)?;
                        }
                        if lock.write(&mut di).is_err() {
                            break; // buffer full
                        }
                    }
                }
            }
            drop(lock); // release before reading
        }
        Ok(context.dir_buffer.read(marker, buffer))
    }

    fn rename(
        &self,
        context: &Self::FileContext,
        file_name: &U16CStr,
        new_file_name: &U16CStr,
        _replace: bool,
    ) -> Result<()> {
        let from = resolve(&self.root, file_name);
        let to = resolve(&self.root, new_file_name);
        if let Some(p) = to.parent() {
            fs::create_dir_all(p).map_err(io_to_fsp)?;
        }
        fs::rename(&from, &to).map_err(io_to_fsp)?;
        context.dirty.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn set_delete(
        &self,
        context: &Self::FileContext,
        _file_name: &U16CStr,
        _delete_file: bool,
    ) -> Result<()> {
        context.delete_on_close.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn get_volume_info(&self, out_volume_info: &mut VolumeInfo) -> Result<()> {
        // report the REAL free space of the drive backing this mount
        let (total, free) = disk_space(&self.root);
        out_volume_info.total_size = total;
        out_volume_info.free_size = free;
        out_volume_info.set_volume_label("RAGE");
        Ok(())
    }
}

/// real free/total space of the volume that backs `path`
fn disk_space(path: &Path) -> (u64, u64) {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut sectors_per_cluster = 0u32;
    let mut bytes_per_sector = 0u32;
    let mut free_clusters = 0u32;
    let mut total_clusters = 0u32;
    unsafe {
        if GetDiskFreeSpaceW(
            wide.as_ptr(),
            &mut sectors_per_cluster,
            &mut bytes_per_sector,
            &mut free_clusters,
            &mut total_clusters,
        ) != 0
        {
            let cluster = (sectors_per_cluster as u64) * (bytes_per_sector as u64);
            return (total_clusters as u64 * cluster, free_clusters as u64 * cluster);
        }
    }
    // fallback: not fatal, report something sane
    (1024 * 1024 * 1024 * 1024, 512 * 1024 * 1024 * 1024)
}

#[link(name = "kernel32")]
extern "system" {
    fn GetDiskFreeSpaceW(
        root: *const u16,
        sectors_per_cluster: *mut u32,
        bytes_per_sector: *mut u32,
        free_clusters: *mut u32,
        total_clusters: *mut u32,
    ) -> i32; // BOOL
}

/// list "." ".." and children of a directory (never expose the store)
fn dir_entries(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut out = vec![
        (".".to_string(), dir.to_path_buf()),
        ("..".to_string(), dir.to_path_buf()),
    ];
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name == ".rage" || name == ".lux" {
                continue; // the store is an implementation detail, not user data
            }
            out.push((name, e.path()));
        }
    }
    out
}

/// build volume params for a RAGE mount
pub fn volume_params() -> VolumeParams {
    let mut vp = VolumeParams::new();
    vp.sector_size(512)
        .sectors_per_allocation_unit(1)
        .max_component_length(255)
        .file_info_timeout(0) // never cache: always ask us, never show stale data
        .persistent_acls(false)
        .case_preserved_names(true)
        .case_sensitive_search(false)
        .unicode_on_disk(true)
        .read_only_volume(false)
        .flush_and_purge_on_cleanup(true)
        .post_cleanup_when_modified_only(true)
        .supports_posix_unlink_rename(false)
        .filesystem_name("RAGE");
    vp
}

/// mount and run until ctrl-c. `drive` is e.g. "R:" or None for next free.
pub fn mount_and_run(root: PathBuf, store: Store, drive: Option<String>) -> std::result::Result<(), String> {
    winfsp::winfsp_init_or_die();

    let params = volume_params();
    let ctx = RageFs::new(root, store);
    let mut host =
        FileSystemHost::new(params, ctx).map_err(|e| format!("host create: {e:?}"))?;

    let mount = match drive {
        Some(d) => d,
        None => String::new(),
    };
    if mount.is_empty() {
        let mp = winfsp::host::MountPoint::NextFreeDrive;
        host.mount(mp).map_err(|e| format!("mount: {e:?}"))?;
    } else {
        host.mount(mount.as_str())
            .map_err(|e| format!("mount {mount}: {e:?}"))?;
    }

    FileSystemHost::<RageFs>::start(&mut host).map_err(|e| format!("start: {e:?}"))?;
    println!(
        "rage: mounted — every write is snapshotted on close. ctrl-c to unmount."
    );

    crate::watch::wait_for_ctrlc();

    host.unmount();
    host.stop();
    println!("rage: unmounted — history preserved");
    Ok(())
}
