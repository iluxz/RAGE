//! RAGE on-disk format — no NTFS underneath, we own every byte.
//!
//! layout (4 KiB blocks):
//! ```text
//! block 0        superblock
//! block 1..N     journal (redo log, circular)
//! next M         block allocation bitmap
//! next K         inode table
//! rest           data blocks
//! ```
//!
//! crash safety: every mutation goes through the journal first.
//! power dies mid-write → replay on mount. the thing windows could never do.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAGIC: &[u8; 8] = b"RAGEFS1\0";
pub const BLOCK_SIZE: usize = 4096;
pub const VERSION: u32 = 1;

/// direct pointers per inode + one indirect block
pub const N_DIRECT: usize = 12;
/// inodes per table block (computed from the real struct size — do NOT hardcode)
pub const INODE_SIZE: usize = std::mem::size_of::<Inode>();
pub const INODES_PER_BLOCK: usize = BLOCK_SIZE / INODE_SIZE;
/// dirent: 2-byte inode + 1-byte name len + 1 reserved + 252 name = 256
pub const DIRENT_SIZE: usize = 256;
pub const DIRENTS_PER_BLOCK: usize = BLOCK_SIZE / DIRENT_SIZE; // 16
pub const MAX_NAME: usize = 252;
/// name bytes that actually fit the on-disk dirent (256 - 8 header).
/// rust's Dirent struct has name[252] but only DIRENT_SIZE bytes are ever
/// persisted, so bytes 248..252 never survive a round trip.
pub const PERSIST_NAME: usize = DIRENT_SIZE - 8; // 248
pub const ROOT_INO: u32 = 1;
/// journal blocks
pub const JOURNAL_BLOCKS: u32 = 64;

pub const S_IFDIR: u16 = 0o040000;
pub const S_IFREG: u16 = 0o100000;

/// on-disk superblock (fits in block 0)
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Superblock {
    pub magic: [u8; 8],
    pub version: u32,
    pub block_size: u32,
    pub total_blocks: u64,
    pub journal_start: u32,
    pub journal_blocks: u32,
    pub bitmap_start: u32,
    pub bitmap_blocks: u32,
    pub inode_start: u32,
    pub inode_blocks: u32,
    pub inode_count: u32,
    pub free_blocks: u64,
    pub free_inodes: u64,
    pub root_ino: u32,
    pub mount_count: u32,
    pub last_mount: u64,
    pub last_unmount: u64,
    pub state: u32, // 0 = clean, 1 = dirty (needs journal replay)
    pub _pad: [u8; 1896],
}

/// 64-byte on-disk inode
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Inode {
    pub mode: u16,
    pub nlink: u16,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub atime: u64,
    pub mtime: u64,
    pub ctime: u64,
    pub blocks: u32,
    pub _pad: u32,
    pub direct: [u32; N_DIRECT],
    pub indirect: u32,
    pub _pad2: [u8; 4],
}

impl Inode {
    pub fn empty() -> Self {
        Inode {
            mode: 0,
            nlink: 0,
            uid: 0,
            gid: 0,
            size: 0,
            atime: 0,
            mtime: 0,
            ctime: 0,
            blocks: 0,
            _pad: 0,
            direct: [0; N_DIRECT],
            indirect: 0,
            _pad2: [0; 4],
        }
    }
    pub fn is_dir(&self) -> bool {
        self.mode & S_IFDIR != 0
    }
    pub fn is_reg(&self) -> bool {
        self.mode & S_IFREG != 0
    }
}

/// 256-byte directory entry
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Dirent {
    pub ino: u32,
    pub name_len: u16,
    pub file_type: u16, // S_IFREG / S_IFDIR
    pub name: [u8; MAX_NAME],
}

impl Dirent {
    pub fn empty() -> Self {
        Dirent {
            ino: 0,
            name_len: 0,
            file_type: 0,
            name: [0; MAX_NAME],
        }
    }
    pub fn name_str(&self) -> String {
        String::from_utf8_lossy(&self.name[..self.name_len as usize]).to_string()
    }
    pub fn set_name(&mut self, n: &str) {
        let b = n.as_bytes();
        let l = b.len().min(PERSIST_NAME); // only 248 bytes are ever persisted
        self.name[..l].copy_from_slice(&b[..l]);
        self.name_len = l as u16;
    }
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// journal record kinds
pub const J_BEGIN: u8 = 1;
pub const J_BLOCK: u8 = 2; // raw block write
pub const J_COMMIT: u8 = 3;

// ───────────────────────── journal ─────────────────────────
//
// layout inside the journal area (blocks journal_start .. +JOURNAL_BLOCKS):
//   block journal_start          → journal header {head, tail, txid, state}
//   blocks after that, in PAIRS  → slots: [header block][data block]
//
// a transaction: append J_BLOCK slots (header + full 4096 data), then J_COMMIT.
// crash before COMMIT  → discard (records ignored)
// crash after COMMIT   → replay on mount (apply data blocks in order)
// replay is idempotent, so re-applying is always safe.

#[repr(C)]
#[derive(Clone, Copy)]
pub struct JournalHeader {
    pub magic: [u8; 8], // "RAGEJRN1"
    pub head: u32,      // next slot index to write
    pub tail: u32,      // oldest slot not yet reset
    pub txid: u64,      // last issued transaction id
    pub slots: u32,     // total slots available
    pub _pad: [u8; 4064],
}

pub const J_MAGIC: &[u8; 8] = b"RAGEJRN1";
const SLOT_HEADER_SIZE: usize = 32;

fn slot_blocks(sb: &Superblock, slot: u32) -> (u64, u64) {
    // slot 0 starts at journal_start+1, each slot takes 2 blocks
    let base = sb.journal_start as u64 + 1 + (slot as u64) * 2;
    (base, base + 1)
}

pub fn journal_slots(sb: &Superblock) -> u32 {
    // header takes 1 block; remaining blocks in pairs
    (sb.journal_blocks.saturating_sub(1)) / 2
}

/// initialize journal header inside a freshly formatted image
pub fn journal_init(dev: &mut BlockDev, sb: &Superblock) -> Result<(), String> {
    let jh = JournalHeader {
        magic: *J_MAGIC,
        head: 0,
        tail: 0,
        txid: 0,
        slots: journal_slots(sb),
        _pad: [0; 4064],
    };
    let mut buf = [0u8; BLOCK_SIZE];
    buf[..std::mem::size_of::<JournalHeader>()].copy_from_slice(unsafe {
        std::slice::from_raw_parts(&jh as *const _ as *const u8, std::mem::size_of::<JournalHeader>())
    });
    dev.write_block(sb.journal_start as u64, &buf)
}

fn read_journal_header(dev: &mut BlockDev, sb: &Superblock) -> Result<JournalHeader, String> {
    let mut buf = [0u8; BLOCK_SIZE];
    dev.read_block(sb.journal_start as u64, &mut buf)?;
    let jh = unsafe { std::ptr::read_unaligned(buf.as_ptr() as *const JournalHeader) };
    if &jh.magic != J_MAGIC {
        return Err("journal header corrupt (bad magic)".into());
    }
    Ok(jh)
}

fn write_journal_header(
    dev: &mut BlockDev,
    sb: &Superblock,
    jh: &JournalHeader,
) -> Result<(), String> {
    let mut buf = [0u8; BLOCK_SIZE];
    buf[..std::mem::size_of::<JournalHeader>()].copy_from_slice(unsafe {
        std::slice::from_raw_parts(jh as *const _ as *const u8, std::mem::size_of::<JournalHeader>())
    });
    dev.write_block(sb.journal_start as u64, &buf)
}

/// an open journal transaction
pub struct Txn<'a> {
    dev: &'a mut BlockDev,
    sb: &'a mut Superblock,
    jh: JournalHeader,
    txid: u64,
}

impl<'a> Txn<'a> {
    /// begin: mark fs dirty, issue txid
    pub fn begin(dev: &'a mut BlockDev, sb: &'a mut Superblock) -> Result<Txn<'a>, String> {
        let mut jh = read_journal_header(dev, sb)?;
        jh.txid += 1;
        sb.state = 1; // DIRTY
        write_journal_header(dev, sb, &jh)?;
        write_super(dev, sb)?;
        dev.sync()?;
        Ok(Txn {
            dev,
            sb,
            jh,
            txid: jh.txid,
        })
    }

    /// journal a block write (does NOT touch the real block yet)
    pub fn log_block(&mut self, target: u64, data: &[u8; BLOCK_SIZE]) -> Result<(), String> {
        if self.jh.head >= self.jh.slots {
            // never wrap mid-transaction: earlier records of THIS tx would be
            // stranded past head and silently dropped on apply. the journal is
            // reset by every commit, so full here means genuinely full.
            return Err("journal full mid-transaction".into());
        }
        let (hb, db) = slot_blocks(self.sb, self.jh.head);
        let mut hdr = [0u8; BLOCK_SIZE];
        hdr[0] = J_BLOCK;
        hdr[1..9].copy_from_slice(&self.txid.to_le_bytes());
        hdr[9..17].copy_from_slice(&target.to_le_bytes());
        self.dev.write_block(hb, &hdr)?;
        self.dev.write_block(db, data)?;
        self.jh.head += 1;
        write_journal_header(self.dev, self.sb, &self.jh)?;
        Ok(())
    }

    /// commit: fsync journal, apply all logged blocks, reset journal, mark clean
    pub fn commit(mut self) -> Result<(), String> {
        // 1. journal must be on disk before anything real changes
        self.dev.sync()?;

        // 2. apply: walk slots from tail to head, apply our txid's blocks in order
        let mut slot = self.jh.tail;
        while slot != self.jh.head {
            let (hb, db) = slot_blocks(self.sb, slot);
            let mut hdr = [0u8; BLOCK_SIZE];
            self.dev.read_block(hb, &mut hdr)?;
            if hdr[0] == J_BLOCK {
                let tx = u64::from_le_bytes(hdr[1..9].try_into().unwrap());
                if tx == self.txid {
                    let target = u64::from_le_bytes(hdr[9..17].try_into().unwrap());
                    let mut data = [0u8; BLOCK_SIZE];
                    self.dev.read_block(db, &mut data)?;
                    self.dev.write_block(target, &data)?;
                }
            }
            slot += 1;
            if slot >= self.jh.slots {
                slot = 0;
            }
            if slot == self.jh.head {
                break;
            }
        }

        // 3. everything applied — reset journal, mark clean
        self.dev.sync()?;
        self.jh.head = 0;
        self.jh.tail = 0;
        write_journal_header(self.dev, self.sb, &self.jh)?;
        self.sb.state = 0; // CLEAN
        write_super(self.dev, self.sb)?;
        self.dev.sync()?;
        Ok(())
    }
}

/// replay committed-but-unapplied transactions. called on mount if state==DIRTY.
pub fn journal_replay(dev: &mut BlockDev, sb: &mut Superblock) -> Result<u32, String> {
    let mut jh = read_journal_header(dev, sb)?;
    if jh.tail == jh.head {
        // nothing pending
        sb.state = 0;
        write_super(dev, sb)?;
        return Ok(0);
    }

    // collect committed txids first
    let mut committed = std::collections::HashSet::new();
    let mut slot = jh.tail;
    let mut guard = 0;
    while slot != jh.head && guard < jh.slots {
        let (hb, _) = slot_blocks(sb, slot);
        let mut hdr = [0u8; BLOCK_SIZE];
        dev.read_block(hb, &mut hdr)?;
        if hdr[0] == J_COMMIT {
            let tx = u64::from_le_bytes(hdr[1..9].try_into().unwrap());
            committed.insert(tx);
        }
        slot = (slot + 1) % jh.slots.max(1);
        guard += 1;
    }

    // second pass: apply committed tx blocks in journal order
    let mut applied = 0u32;
    let mut slot = jh.tail;
    let mut guard = 0;
    while slot != jh.head && guard < jh.slots {
        let (hb, db) = slot_blocks(sb, slot);
        let mut hdr = [0u8; BLOCK_SIZE];
        dev.read_block(hb, &mut hdr)?;
        if hdr[0] == J_BLOCK {
            let tx = u64::from_le_bytes(hdr[1..9].try_into().unwrap());
            if committed.contains(&tx) {
                let target = u64::from_le_bytes(hdr[9..17].try_into().unwrap());
                let mut data = [0u8; BLOCK_SIZE];
                dev.read_block(db, &mut data)?;
                dev.write_block(target, &data)?;
                applied += 1;
            }
        }
        slot = (slot + 1) % jh.slots.max(1);
        guard += 1;
    }

    // reset journal, mark clean
    dev.sync()?;
    jh.head = 0;
    jh.tail = 0;
    write_journal_header(dev, sb, &jh)?;
    sb.state = 0;
    write_super(dev, sb)?;
    dev.sync()?;
    Ok(applied)
}

/// a raw block device over a file
pub struct BlockDev {
    pub file: File,
    pub total_blocks: u64,
    /// write-ahead log: deferred (target, data) pairs, applied only on commit
    wal: Vec<(u64, [u8; BLOCK_SIZE])>,
    /// when true, write_block defers into wal instead of hitting the disk
    deferring: bool,
    /// capacity guard so a giant write can't overflow the journal
    wal_limit: usize,
}

impl BlockDev {
    /// open an existing image
    pub fn open(path: &Path) -> Result<BlockDev, String> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| e.to_string())?;
        let len = file.metadata().map_err(|e| e.to_string())?.len();
        // fail loudly NOW instead of "block N out of range" on every later op
        if len == 0 {
            return Err(format!(
                "{} is 0 bytes — refusing to open (set_len never took effect? \
                 if the file lives on a mounted ragefs, the kernel module must \
                 persist truncate — see rage_fill_vfs_inode i_op fix)",
                path.display()
            ));
        }
        if len % BLOCK_SIZE as u64 != 0 {
            return Err(format!(
                "{} is {len} bytes — not a multiple of {BLOCK_SIZE} (truncated or partial image)",
                path.display()
            ));
        }
        Ok(BlockDev {
            file,
            total_blocks: len / BLOCK_SIZE as u64,
            wal: Vec::new(),
            deferring: false,
            wal_limit: 0,
        })
    }

    pub fn read_block(&mut self, n: u64, buf: &mut [u8]) -> Result<(), String> {
        if n >= self.total_blocks {
            return Err(format!("block {n} out of range"));
        }
        // deferred writes are visible to subsequent reads (read-your-writes)
        if self.deferring {
            for (t, data) in self.wal.iter().rev() {
                if *t == n {
                    buf.copy_from_slice(data);
                    return Ok(());
                }
            }
        }
        self.file
            .seek(SeekFrom::Start(n * BLOCK_SIZE as u64))
            .map_err(|e| e.to_string())?;
        self.file.read_exact(buf).map_err(|e| e.to_string())
    }

    pub fn write_block(&mut self, n: u64, buf: &[u8]) -> Result<(), String> {
        if n >= self.total_blocks {
            return Err(format!("block {n} out of range"));
        }
        if self.deferring {
            // stash for the journal — never touch the real disk before commit.
            // wal_commit() batches these so a huge write can't overflow the journal.
            let mut data = [0u8; BLOCK_SIZE];
            data.copy_from_slice(&buf[..BLOCK_SIZE.min(buf.len())]);
            self.wal.push((n, data));
            return Ok(());
        }
        self.raw_write(n, buf)
    }

    /// bypass the WAL — used by format/journal internals
    fn raw_write(&mut self, n: u64, buf: &[u8]) -> Result<(), String> {
        if n >= self.total_blocks {
            return Err(format!("block {n} out of range"));
        }
        self.file
            .seek(SeekFrom::Start(n * BLOCK_SIZE as u64))
            .map_err(|e| e.to_string())?;
        self.file.write_all(buf).map_err(|e| e.to_string())?;
        self.file.flush().map_err(|e| e.to_string())
    }

    /// start deferring writes (redo logging begins)
    pub fn begin_wal(&mut self) {
        self.wal.clear();
        self.deferring = true;
        // 31 slots × 2 blocks each in a 64-block journal, minus header room
        self.wal_limit = 28;
    }

    /// throw away deferred writes — the op failed, disk is untouched
    pub fn wal_abort(&mut self) {
        self.wal.clear();
        self.deferring = false;
    }

    /// commit: journal the deferred blocks (redo), apply them, reset journal
    ///
    /// if the pending set exceeds one journal's capacity, it is split into
    /// several committed batches — each batch is durable before the next
    /// starts, so a crash loses at most the batch in flight (never the fs).
    pub fn wal_commit(&mut self, sb: &mut Superblock) -> Result<(), String> {
        if !self.deferring {
            return Ok(());
        }
        let pending = std::mem::take(&mut self.wal);
        self.deferring = false;

        if pending.is_empty() {
            sb.state = 0;
            write_super(self, sb)?;
            return self.sync();
        }

        // batch so each fits the journal (slots - 1 for the COMMIT record)
        let jh_probe = read_journal_header(self, sb)?;
        let capacity = (jh_probe.slots.saturating_sub(1)) as usize;
        let batches: Vec<Vec<(u64, [u8; BLOCK_SIZE])>> = if pending.len() <= capacity {
            vec![pending.clone()]
        } else {
            pending.chunks(capacity).map(|c| c.to_vec()).collect()
        };

        for batch in &batches {
            self.commit_batch(sb, batch)?;
        }

        // all batches applied — reset journal, mark clean
        let mut jh = read_journal_header(self, sb)?;
        jh.head = 0;
        jh.tail = 0;
        write_journal_header(self, sb, &jh)?;
        sb.state = 0;
        write_super(self, sb)?;
        self.sync()?;
        Ok(())
    }

    /// one durable batch: write redo records + COMMIT, fsync, apply, fsync
    fn commit_batch(
        &mut self,
        sb: &mut Superblock,
        batch: &[(u64, [u8; BLOCK_SIZE])],
    ) -> Result<(), String> {
        let mut jh = read_journal_header(self, sb)?;
        jh.txid += 1;
        let txid = jh.txid;

        // this batch must fit without wrapping: a mid-batch wrap would strand
        // the records already written past the reset point. every prior batch
        // is already applied + synced, so resetting here is safe.
        if (jh.head as usize) + batch.len() + 1 > jh.slots as usize {
            jh.head = 0;
            jh.tail = 0;
        }

        sb.state = 1; // DIRTY while this batch is in flight
        write_super(self, sb)?;

        for (target, data) in batch {
            if jh.head >= jh.slots {
                jh.head = 0;
                jh.tail = 0;
            }
            let (hb, db) = slot_blocks(sb, jh.head);
            let mut hdr = [0u8; BLOCK_SIZE];
            hdr[0] = J_BLOCK;
            hdr[1..9].copy_from_slice(&txid.to_le_bytes());
            hdr[9..17].copy_from_slice(&target.to_le_bytes());
            self.raw_write(hb, &hdr)?;
            self.raw_write(db, data)?;
            jh.head += 1;
        }
        if jh.head >= jh.slots {
            jh.head = 0;
            jh.tail = 0;
        }
        {
            let (hb, _) = slot_blocks(sb, jh.head);
            let mut hdr = [0u8; BLOCK_SIZE];
            hdr[0] = J_COMMIT;
            hdr[1..9].copy_from_slice(&txid.to_le_bytes());
            self.raw_write(hb, &hdr)?;
            jh.head += 1;
        }
        write_journal_header(self, sb, &jh)?;
        self.sync()?; // point of no return

        for (target, data) in batch {
            self.raw_write(*target, data)?;
        }
        self.sync()?;
        Ok(())
    }

    /// fsync the whole device — the "did the power die yet" test
    pub fn sync(&mut self) -> Result<(), String> {
        self.file.flush().map_err(|e| e.to_string())?;
        self.file.sync_all().map_err(|e| e.to_string())
    }
}

/// format an image file as RAGEFS from scratch
pub fn format(path: &Path, size_bytes: u64) -> Result<(), String> {
    let total_blocks = size_bytes / BLOCK_SIZE as u64;
    if total_blocks < 64 {
        return Err("image too small (need >= 256 KiB)".into());
    }

    // create/truncate the image
    {
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .map_err(|e| e.to_string())?;
        f.set_len(total_blocks * BLOCK_SIZE as u64)
            .map_err(|e| e.to_string())?;
        // belt against silent no-ops: verify the size actually took effect
        // (a filesystem that lies about truncate — e.g. simple_setattr
        // fallback with no i_op->setattr — would otherwise pass set_len's
        // Result check while the file stays tiny)
        let want = total_blocks * BLOCK_SIZE as u64;
        let got = f.metadata().map_err(|e| e.to_string())?.len();
        if got != want {
            return Err(format!(
                "set_len reported success but {} is {got} bytes (expected {want}) — \
                 the filesystem did not persist the size",
                path.display()
            ));
        }
        f.sync_all().map_err(|e| e.to_string())?;
    }

    let mut dev = BlockDev::open(path)?;

    // layout
    let journal_start: u32 = 1;
    let bitmap_start: u32 = journal_start + JOURNAL_BLOCKS;
    // enough bitmap blocks for total_blocks bits
    let bitmap_blocks = ((total_blocks + (BLOCK_SIZE as u64 * 8 - 1)) / (BLOCK_SIZE as u64 * 8)) as u32;
    let inode_start: u32 = bitmap_start + bitmap_blocks;
    let inode_count: u32 = 1024; // plenty
    let inode_blocks = (inode_count + INODES_PER_BLOCK as u32 - 1) / INODES_PER_BLOCK as u32;
    let data_start: u64 = (inode_start + inode_blocks) as u64;
    if data_start >= total_blocks {
        return Err("image too small for metadata".into());
    }

    let sb = Superblock {
        magic: *MAGIC,
        version: VERSION,
        block_size: BLOCK_SIZE as u32,
        total_blocks,
        journal_start,
        journal_blocks: JOURNAL_BLOCKS,
        bitmap_start,
        bitmap_blocks,
        inode_start,
        inode_blocks,
        inode_count,
        free_blocks: total_blocks - data_start - 1, // -1: root dir's data block
        free_inodes: (inode_count - 1) as u64, // inode 0 unused, 1 = root
        root_ino: ROOT_INO,
        mount_count: 0,
        last_mount: 0,
        last_unmount: 0,
        state: 0, // clean
        _pad: [0; 1896],
    };

    let mut buf = [0u8; BLOCK_SIZE];
    buf[..std::mem::size_of::<Superblock>()]
        .copy_from_slice(unsafe { std::slice::from_raw_parts(&sb as *const _ as *const u8, std::mem::size_of::<Superblock>()) });
    dev.write_block(0, &buf)?;

    // zero the journal
    let z = [0u8; BLOCK_SIZE];
    for i in 0..JOURNAL_BLOCKS as u64 {
        dev.write_block(journal_start as u64 + i, &z)?;
    }

    // bitmap: mark metadata blocks + root's data block as used
    let mut bm = vec![0u8; BLOCK_SIZE as usize * bitmap_blocks as usize];
    let mark = |bm: &mut Vec<u8>, b: u64| {
        let idx = (b / 8) as usize;
        let bit = (b % 8) as u8;
        if idx < bm.len() {
            bm[idx] |= 1 << bit;
        }
    };
    for b in 0..data_start {
        mark(&mut bm, b);
    }
    // root dir gets the first data block
    let root_data: u64 = data_start;
    mark(&mut bm, root_data);
    for i in 0..bitmap_blocks as u64 {
        let start = (i * BLOCK_SIZE as u64) as usize;
        let end = (start + BLOCK_SIZE as usize).min(bm.len());
        dev.write_block(bitmap_start as u64 + i, &bm[start..end])?;
    }

    // inode table: zeroed, then root inode
    let z = [0u8; BLOCK_SIZE];
    for i in 0..inode_blocks as u64 {
        dev.write_block(inode_start as u64 + i, &z)?;
    }
    let mut root = Inode::empty();
    root.mode = S_IFDIR | 0o755;
    root.nlink = 2;
    root.size = DIRENT_SIZE as u64 * 2; // "." and ".."
    root.atime = now();
    root.mtime = now();
    root.ctime = now();
    root.blocks = 1;
    root.direct[0] = root_data as u32;
    write_inode(&mut dev, &sb, ROOT_INO, &root)?;

    // root directory: "." and ".."
    let mut dbuf = [0u8; BLOCK_SIZE];
    let mut d = Dirent::empty();
    d.ino = ROOT_INO;
    d.file_type = S_IFDIR;
    d.set_name(".");
    dbuf[..DIRENT_SIZE].copy_from_slice(unsafe {
        std::slice::from_raw_parts(&d as *const _ as *const u8, DIRENT_SIZE)
    });
    let mut d2 = Dirent::empty();
    d2.ino = ROOT_INO;
    d2.file_type = S_IFDIR;
    d2.set_name("..");
    dbuf[DIRENT_SIZE..DIRENT_SIZE * 2]
        .copy_from_slice(unsafe { std::slice::from_raw_parts(&d2 as *const _ as *const u8, DIRENT_SIZE) });
    dev.write_block(root_data, &dbuf)?;

    // journal header lives in block journal_start
    journal_init(&mut dev, &sb)?;

    dev.sync()?;
    Ok(())
}

/// read the superblock
pub fn read_super(dev: &mut BlockDev) -> Result<Superblock, String> {
    let mut buf = [0u8; BLOCK_SIZE];
    dev.read_block(0, &mut buf)?;
    let sb = unsafe { std::ptr::read_unaligned(buf.as_ptr() as *const Superblock) };
    if &sb.magic != MAGIC {
        return Err("not a RAGEFS image (bad magic)".into());
    }
    if sb.block_size as usize != BLOCK_SIZE {
        return Err(format!("unsupported block size {}", sb.block_size));
    }
    Ok(sb)
}

/// read one inode (ino is 1-based)
pub fn read_inode(dev: &mut BlockDev, sb: &Superblock, ino: u32) -> Result<Inode, String> {
    if ino == 0 || ino > sb.inode_count {
        return Err(format!("inode {ino} out of range"));
    }
    let idx = ino - 1;
    let blk = sb.inode_start as u64 + (idx as u64 / INODES_PER_BLOCK as u64);
    let off = (idx as usize % INODES_PER_BLOCK) * INODE_SIZE;
    let mut buf = [0u8; BLOCK_SIZE];
    dev.read_block(blk, &mut buf)?;
    Ok(unsafe { std::ptr::read_unaligned(buf.as_ptr().add(off) as *const Inode) })
}

/// write one inode
pub fn write_inode(
    dev: &mut BlockDev,
    sb: &Superblock,
    ino: u32,
    node: &Inode,
) -> Result<(), String> {
    if ino == 0 || ino > sb.inode_count {
        return Err(format!("inode {ino} out of range"));
    }
    let idx = ino - 1;
    let blk = sb.inode_start as u64 + (idx as u64 / INODES_PER_BLOCK as u64);
    let off = (idx as usize % INODES_PER_BLOCK) * INODE_SIZE;
    let mut buf = [0u8; BLOCK_SIZE];
    dev.read_block(blk, &mut buf)?;
    let bytes = unsafe {
        std::slice::from_raw_parts(node as *const _ as *const u8, std::mem::size_of::<Inode>())
    };
    buf[off..off + INODE_SIZE].copy_from_slice(bytes);
    dev.write_block(blk, &buf)
}

/// read the block bitmap into memory
fn read_bitmap(dev: &mut BlockDev, sb: &Superblock) -> Result<Vec<u8>, String> {
    let mut bm = vec![0u8; BLOCK_SIZE as usize * sb.bitmap_blocks as usize];
    for i in 0..sb.bitmap_blocks as u64 {
        let start = (i * BLOCK_SIZE as u64) as usize;
        let end = start + BLOCK_SIZE as usize;
        let mut buf = [0u8; BLOCK_SIZE];
        dev.read_block(sb.bitmap_start as u64 + i, &mut buf)?;
        bm[start..end].copy_from_slice(&buf);
    }
    Ok(bm)
}

fn write_bitmap(dev: &mut BlockDev, sb: &Superblock, bm: &[u8]) -> Result<(), String> {
    for i in 0..sb.bitmap_blocks as u64 {
        let start = (i * BLOCK_SIZE as u64) as usize;
        let end = (start + BLOCK_SIZE as usize).min(bm.len());
        dev.write_block(sb.bitmap_start as u64 + i, &bm[start..end])?;
    }
    Ok(())
}

/// allocate a free block, returns block number
pub fn alloc_block(dev: &mut BlockDev, sb: &mut Superblock) -> Result<u64, String> {
    let mut bm = read_bitmap(dev, sb)?;
    for b in 0..sb.total_blocks {
        let idx = (b / 8) as usize;
        let bit = (b % 8) as u8;
        if idx < bm.len() && bm[idx] & (1 << bit) == 0 {
            bm[idx] |= 1 << bit;
            write_bitmap(dev, sb, &bm)?;
            sb.free_blocks = sb.free_blocks.saturating_sub(1);
            return Ok(b);
        }
    }
    Err("no free blocks".into())
}

pub fn free_block(dev: &mut BlockDev, sb: &mut Superblock, b: u64) -> Result<(), String> {
    let mut bm = read_bitmap(dev, sb)?;
    let idx = (b / 8) as usize;
    let bit = (b % 8) as u8;
    if idx < bm.len() {
        bm[idx] &= !(1 << bit);
        write_bitmap(dev, sb, &bm)?;
        sb.free_blocks += 1;
    }
    Ok(())
}

/// allocate a free inode (1-based)
pub fn alloc_inode(dev: &mut BlockDev, sb: &mut Superblock) -> Result<u32, String> {
    for ino in 2..=sb.inode_count {
        let node = read_inode(dev, sb, ino)?;
        if node.mode == 0 && node.nlink == 0 {
            sb.free_inodes = sb.free_inodes.saturating_sub(1); // keep counter honest
            return Ok(ino);
        }
    }
    Err("no free inodes".into())
}

pub fn free_inode(dev: &mut BlockDev, sb: &mut Superblock, ino: u32) -> Result<(), String> {
    let mut node = read_inode(dev, sb, ino)?;
    node = Inode::empty();
    write_inode(dev, sb, ino, &node)?;
    sb.free_inodes += 1;
    Ok(())
}

/// write the superblock back
pub fn write_super(dev: &mut BlockDev, sb: &Superblock) -> Result<(), String> {
    let mut buf = [0u8; BLOCK_SIZE];
    buf[..std::mem::size_of::<Superblock>()]
        .copy_from_slice(unsafe {
            std::slice::from_raw_parts(sb as *const _ as *const u8, std::mem::size_of::<Superblock>())
        });
    dev.write_block(0, &buf)
}

// ───────────────────────── data path ─────────────────────────

/// resolve logical file block -> physical block (0 = hole)
fn bmap(dev: &mut BlockDev, node: &Inode, lb: u32) -> Result<u32, String> {
    if (lb as usize) < N_DIRECT {
        return Ok(node.direct[lb as usize]);
    }
    if node.indirect == 0 {
        return Ok(0);
    }
    let idx = lb as usize - N_DIRECT;
    if idx >= BLOCK_SIZE / 4 {
        return Ok(0); // beyond single-indirect capacity (1024 entries)
    }
    let mut buf = [0u8; BLOCK_SIZE];
    dev.read_block(node.indirect as u64, &mut buf)?;
    let off = idx * 4;
    Ok(u32::from_le_bytes(buf[off..off + 4].try_into().unwrap()))
}

/// ensure logical block exists, allocating if needed. returns physical block.
fn bmap_alloc(dev: &mut BlockDev, sb: &mut Superblock, node: &mut Inode, lb: u32) -> Result<u32, String> {
    let existing = bmap(dev, node, lb)?;
    if existing != 0 {
        return Ok(existing);
    }
    if (lb as usize) >= N_DIRECT + BLOCK_SIZE / 4 {
        // single-indirect max: 12 + 1024 blocks = ~4 MiB. error instead of
        // panicking on an out-of-range indirect index.
        return Err(format!("file too large (single-indirect limit, logical block {lb})"));
    }
    let phys = alloc_block(dev, sb)?;
    if (lb as usize) < N_DIRECT {
        node.direct[lb as usize] = phys as u32;
    } else {
        if node.indirect == 0 {
            node.indirect = alloc_block(dev, sb)? as u32;
        }
        let idx = lb as usize - N_DIRECT;
        let mut buf = [0u8; BLOCK_SIZE];
        dev.read_block(node.indirect as u64, &mut buf)?;
        let off = idx * 4;
        buf[off..off + 4].copy_from_slice(&(phys as u32).to_le_bytes());
        dev.write_block(node.indirect as u64, &buf)?;
    }
    node.blocks += 1;
    Ok(phys as u32)
}

/// read file bytes at offset
pub fn file_read(
    dev: &mut BlockDev,
    node: &Inode,
    offset: u64,
    buf: &mut [u8],
) -> Result<usize, String> {
    if offset >= node.size {
        return Ok(0);
    }
    let mut done = 0usize;
    let mut pos = offset;
    while done < buf.len() && pos < node.size {
        let lb = (pos / BLOCK_SIZE as u64) as u32;
        let in_block = (pos % BLOCK_SIZE as u64) as usize;
        let phys = bmap(dev, node, lb)?;
        // never read past EOF, even mid-block
        let want = std::cmp::min(
            BLOCK_SIZE - in_block,
            std::cmp::min(buf.len() - done, (node.size - pos) as usize),
        );
        if phys == 0 {
            // sparse hole reads as zeros
            buf[done..done + want].fill(0);
        } else {
            let mut bb = [0u8; BLOCK_SIZE];
            dev.read_block(phys as u64, &mut bb)?;
            let avail = std::cmp::min(want, BLOCK_SIZE - in_block);
            buf[done..done + avail].copy_from_slice(&bb[in_block..in_block + avail]);
        }
        done += want;
        pos += want as u64;
    }
    Ok(done)
}

/// write file bytes at offset (extends size as needed)
pub fn file_write(
    dev: &mut BlockDev,
    sb: &mut Superblock,
    node: &mut Inode,
    offset: u64,
    data: &[u8],
) -> Result<usize, String> {
    let mut done = 0usize;
    let mut pos = offset;
    while done < data.len() {
        let lb = (pos / BLOCK_SIZE as u64) as u32;
        let in_block = (pos % BLOCK_SIZE as u64) as usize;
        let phys = bmap_alloc(dev, sb, node, lb)?;
        let want = std::cmp::min(BLOCK_SIZE - in_block, data.len() - done);
        let mut bb = [0u8; BLOCK_SIZE];
        if want < BLOCK_SIZE {
            dev.read_block(phys as u64, &mut bb)?; // partial write needs old bytes
        }
        bb[in_block..in_block + want].copy_from_slice(&data[done..done + want]);
        dev.write_block(phys as u64, &bb)?;
        done += want;
        pos += want as u64;
    }
    let end = offset + data.len() as u64;
    if end > node.size {
        node.size = end;
    }
    node.mtime = now();
    node.ctime = now();
    Ok(done)
}

/// truncate file to size (frees blocks beyond)
pub fn file_truncate(
    dev: &mut BlockDev,
    sb: &mut Superblock,
    node: &mut Inode,
    new_size: u64,
) -> Result<(), String> {
    let old_blocks = (node.size.div_ceil(BLOCK_SIZE as u64)) as u32;
    let new_blocks = (new_size.div_ceil(BLOCK_SIZE as u64)) as u32;
    if new_blocks < old_blocks {
        for lb in new_blocks..old_blocks {
            let phys = bmap(dev, node, lb)?;
            if phys != 0 {
                free_block(dev, sb, phys as u64)?;
                if (lb as usize) < N_DIRECT {
                    node.direct[lb as usize] = 0;
                }
            }
        }
        if new_blocks <= N_DIRECT as u32 && node.indirect != 0 {
            free_block(dev, sb, node.indirect as u64)?;
            node.indirect = 0;
        }
        node.blocks = new_blocks;
    }
    node.size = new_size;
    node.mtime = now();
    Ok(())
}

// ───────────────────────── directory ops ─────────────────────────

/// read all dirents of a directory
pub fn dir_read(dev: &mut BlockDev, node: &Inode) -> Result<Vec<Dirent>, String> {
    let mut out = Vec::new();
    let nblocks = node.size.div_ceil(BLOCK_SIZE as u64) as u32;
    for lb in 0..nblocks {
        let phys = bmap(dev, node, lb)?;
        if phys == 0 {
            continue;
        }
        let mut buf = [0u8; BLOCK_SIZE];
        dev.read_block(phys as u64, &mut buf)?;
        for i in 0..DIRENTS_PER_BLOCK {
            let off = i * DIRENT_SIZE;
            let d = unsafe { std::ptr::read_unaligned(buf.as_ptr().add(off) as *const Dirent) };
            if d.ino != 0 {
                out.push(d);
            }
        }
    }
    Ok(out)
}

/// append a dirent to a directory
pub fn dir_append(
    dev: &mut BlockDev,
    sb: &mut Superblock,
    node: &mut Inode,
    ino: u32,
    name: &str,
    file_type: u16,
) -> Result<(), String> {
    if name.is_empty() || name.len() > PERSIST_NAME {
        // reject instead of silently truncating (truncated names collide)
        return Err(format!("invalid name length {} (1..={PERSIST_NAME})", name.len()));
    }
    let mut d = Dirent::empty();
    d.ino = ino;
    d.file_type = file_type;
    d.set_name(name);
    let bytes =
        unsafe { std::slice::from_raw_parts(&d as *const _ as *const u8, DIRENT_SIZE) };
    let off = node.size; // always append
    file_write(dev, sb, node, off, bytes)?;
    node.nlink = node.nlink.max(1);
    Ok(())
}

/// remove a dirent by name (marks ino=0, keeps layout stable)
pub fn dir_remove(dev: &mut BlockDev, node: &mut Inode, name: &str) -> Result<Option<u32>, String> {
    let nblocks = node.size.div_ceil(BLOCK_SIZE as u64) as u32;
    for lb in 0..nblocks {
        let phys = bmap(dev, node, lb)?;
        if phys == 0 {
            continue;
        }
        let mut buf = [0u8; BLOCK_SIZE];
        dev.read_block(phys as u64, &mut buf)?;
        for i in 0..DIRENTS_PER_BLOCK {
            let off = i * DIRENT_SIZE;
            let mut d =
                unsafe { std::ptr::read_unaligned(buf.as_ptr().add(off) as *const Dirent) };
            if d.ino != 0 && d.name_str() == name {
                let removed = d.ino;
                d.ino = 0;
                d.name_len = 0;
                let bytes =
                    unsafe { std::slice::from_raw_parts(&d as *const _ as *const u8, DIRENT_SIZE) };
                buf[off..off + DIRENT_SIZE].copy_from_slice(bytes);
                dev.write_block(phys as u64, &buf)?;
                return Ok(Some(removed));
            }
        }
    }
    Ok(None)
}

/// find a child dirent by name
pub fn dir_find(dev: &mut BlockDev, node: &Inode, name: &str) -> Result<Option<Dirent>, String> {
    let all = dir_read(dev, node)?;
    Ok(all.into_iter().find(|d| d.ino != 0 && d.name_str() == name))
}

// ───────────────────────── paths ─────────────────────────

/// walk a slash path from root, returning the inode number.
/// `follow_last` = false lets the parent of a not-yet-existing leaf resolve.
pub fn path_lookup(dev: &mut BlockDev, sb: &Superblock, path: &str) -> Result<Option<u32>, String> {
    let mut cur = ROOT_INO;
    let comps: Vec<&str> = path
        .split(['/', '\\'])
        .filter(|c| !c.is_empty() && *c != ".")
        .collect();
    if comps.is_empty() {
        return Ok(Some(ROOT_INO));
    }
    for (i, comp) in comps.iter().enumerate() {
        if *comp == ".." {
            // parent of root is root
            if cur == ROOT_INO {
                continue;
            }
            let node = read_inode(dev, sb, cur)?;
            let ents = dir_read(dev, &node)?;
            if let Some(p) = ents.iter().find(|d| d.name_str() == "..") {
                cur = p.ino;
            }
            continue;
        }
        let node = read_inode(dev, sb, cur)?;
        if !node.is_dir() {
            return Ok(None); // walked through a file
        }
        match dir_find(dev, &node, comp)? {
            Some(d) => cur = d.ino,
            None => {
                // missing component
                if i == comps.len() - 1 {
                    return Ok(None); // caller may want to create it
                }
                return Ok(None);
            }
        }
    }
    Ok(Some(cur))
}

/// create a directory (and parents, like mkdir -p)
pub fn mkdir_p(dev: &mut BlockDev, sb: &mut Superblock, path: &str) -> Result<u32, String> {
    let comps: Vec<&str> = path
        .split(['/', '\\'])
        .filter(|c| !c.is_empty() && *c != "." && *c != "..")
        .collect();
    if comps.is_empty() {
        return Err("cannot create root".into());
    }
    let mut parent_ino = ROOT_INO;
    let mut created = Vec::new();

    for comp in &comps {
        let parent = read_inode(dev, sb, parent_ino)?;
        match dir_find(dev, &parent, comp)? {
            Some(d) => {
                let child = read_inode(dev, sb, d.ino)?;
                if !child.is_dir() {
                    return Err(format!("{} exists and is not a directory", comp));
                }
                parent_ino = d.ino;
            }
            None => {
                // create it
                let ino = alloc_inode(dev, sb)?;
                let mut node = Inode::empty();
                node.mode = S_IFDIR | 0o755;
                node.nlink = 2;
                node.ctime = now();
                node.mtime = node.ctime;
                node.atime = node.ctime;
                // allocate first data block for "." and ".."
                let blk = alloc_block(dev, sb)?;
                node.direct[0] = blk as u32;
                node.blocks = 1;
                node.size = DIRENT_SIZE as u64 * 2;
                write_inode(dev, sb, ino, &node)?;

                // write "." and ".."
                let mut dbuf = [0u8; BLOCK_SIZE];
                let mut d = Dirent::empty();
                d.ino = ino;
                d.file_type = S_IFDIR;
                d.set_name(".");
                dbuf[..DIRENT_SIZE]
                    .copy_from_slice(unsafe { std::slice::from_raw_parts(&d as *const _ as *const u8, DIRENT_SIZE) });
                let mut d2 = Dirent::empty();
                d2.ino = parent_ino;
                d2.file_type = S_IFDIR;
                d2.set_name("..");
                dbuf[DIRENT_SIZE..DIRENT_SIZE * 2]
                    .copy_from_slice(unsafe { std::slice::from_raw_parts(&d2 as *const _ as *const u8, DIRENT_SIZE) });
                dev.write_block(blk, &dbuf)?;

                // link from parent
                let mut pnode = read_inode(dev, sb, parent_ino)?;
                dir_append(dev, sb, &mut pnode, ino, comp, S_IFDIR)?;
                pnode.nlink += 1; // child's ".." points here
                write_inode(dev, sb, parent_ino, &pnode)?;

                created.push((*comp).to_string());
                parent_ino = ino;
            }
        }
    }
    write_super(dev, sb)?;
    Ok(parent_ino)
}

/// create an empty file at path (fails if it exists)
pub fn create_file(dev: &mut BlockDev, sb: &mut Superblock, path: &str) -> Result<u32, String> {
    let (parent_path, name) = split_parent(path);
    if name.is_empty() {
        return Err("invalid file path".into());
    }
    if let Some(existing) = path_lookup(dev, sb, path)? {
        let n = read_inode(dev, sb, existing)?;
        if n.is_dir() {
            return Err(format!("{path} is a directory"));
        }
        return Err(format!("{path} already exists"));
    }
    let parent_ino = if parent_path.is_empty() {
        ROOT_INO
    } else {
        // parents must exist — no auto-create for files
        path_lookup(dev, sb, &parent_path)?
            .ok_or_else(|| format!("parent directory {parent_path} does not exist"))?
    };
    let parent = read_inode(dev, sb, parent_ino)?;
    if !parent.is_dir() {
        return Err(format!("{parent_path} is not a directory"));
    }
    let ino = alloc_inode(dev, sb)?;
    let mut node = Inode::empty();
    node.mode = S_IFREG | 0o644;
    node.nlink = 1;
    node.ctime = now();
    node.mtime = node.ctime;
    node.atime = node.ctime;
    write_inode(dev, sb, ino, &node)?;

    let mut pnode = read_inode(dev, sb, parent_ino)?;
    dir_append(dev, sb, &mut pnode, ino, &name, S_IFREG)?;
    write_inode(dev, sb, parent_ino, &pnode)?;
    write_super(dev, sb)?;
    Ok(ino)
}

/// remove an empty directory
pub fn rmdir(dev: &mut BlockDev, sb: &mut Superblock, path: &str) -> Result<(), String> {
    if path == "/" || path.is_empty() {
        return Err("cannot remove root".into());
    }
    let ino = path_lookup(dev, sb, path)?
        .ok_or_else(|| format!("{path} does not exist"))?;
    if ino == ROOT_INO {
        return Err("cannot remove root".into());
    }
    let node = read_inode(dev, sb, ino)?;
    if !node.is_dir() {
        return Err(format!("{path} is not a directory"));
    }
    let ents = dir_read(dev, &node)?;
    let children = ents
        .iter()
        .filter(|d| d.ino != 0 && d.name_str() != "." && d.name_str() != "..")
        .count();
    if children > 0 {
        return Err(format!("directory not empty ({children} entries)"));
    }
    // free data blocks
    let mut tmp = node;
    file_truncate(dev, sb, &mut tmp, 0)?;
    // unlink from parent
    let (parent_path, name) = split_parent(path);
    let parent_ino = if parent_path.is_empty() {
        ROOT_INO
    } else {
        path_lookup(dev, sb, &parent_path)?.ok_or("parent missing")?
    };
    let mut pnode = read_inode(dev, sb, parent_ino)?;
    dir_remove(dev, &mut pnode, &name)?;
    pnode.nlink = pnode.nlink.saturating_sub(1); // child's ".." no longer points here
    write_inode(dev, sb, parent_ino, &pnode)?;
    free_inode(dev, sb, ino)?;
    write_super(dev, sb)?;
    Ok(())
}

/// remove an empty file
pub fn unlink(dev: &mut BlockDev, sb: &mut Superblock, path: &str) -> Result<(), String> {
    let ino = path_lookup(dev, sb, path)?
        .ok_or_else(|| format!("{path} does not exist"))?;
    if ino == ROOT_INO {
        return Err("cannot remove root".into());
    }
    let mut node = read_inode(dev, sb, ino)?;
    if node.is_dir() {
        return Err(format!("{path} is a directory — use rmdir"));
    }
    file_truncate(dev, sb, &mut node, 0)?;
    let (parent_path, name) = split_parent(path);
    let parent_ino = if parent_path.is_empty() {
        ROOT_INO
    } else {
        path_lookup(dev, sb, &parent_path)?.ok_or("parent missing")?
    };
    let mut pnode = read_inode(dev, sb, parent_ino)?;
    dir_remove(dev, &mut pnode, &name)?;
    write_inode(dev, sb, parent_ino, &pnode)?;
    free_inode(dev, sb, ino)?;
    write_super(dev, sb)?;
    Ok(())
}

/// split "/a/b/c.txt" → ("/a/b", "c.txt")
fn split_parent(path: &str) -> (String, String) {
    let norm = path.replace('\\', "/");
    match norm.rfind('/') {
        Some(i) => {
            let parent = norm[..i].to_string();
            let name = norm[i + 1..].to_string();
            (parent, name)
        }
        None => (String::new(), norm),
    }
}

// ───────────────────────── fsck ─────────────────────────

/// result of a full filesystem consistency check
#[derive(Default)]
pub struct FsckReport {
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    pub files: usize,
    pub dirs: usize,
    pub used_blocks: usize,
    pub orphan_blocks: usize,
    pub free_mismatch: bool,
}

impl FsckReport {
    pub fn clean(&self) -> bool {
        self.errors.is_empty()
    }
}

/// verify the image is internally consistent:
/// - every inode's blocks are marked used in the bitmap
/// - no two inodes share a block
/// - directory entries point at live inodes
/// - ".." of every dir points at its real parent
/// - free_block counter matches the bitmap
/// - no orphaned blocks (used by nobody)
pub fn fsck(dev: &mut BlockDev, sb: &mut Superblock) -> Result<FsckReport, String> {
    let mut rep = FsckReport::default();

    // ── 1. walk the tree from root, mark reachable blocks + inodes ──
    let mut seen_inos = std::collections::HashSet::new();
    let mut seen_blocks = std::collections::HashSet::new();
    let mut queue: std::collections::VecDeque<(u32, String, u32)> = std::collections::VecDeque::new();
    queue.push_back((ROOT_INO, String::new(), ROOT_INO)); // ino, path, parent_ino

    while let Some((ino, path, parent)) = queue.pop_front() {
        if !seen_inos.insert(ino) {
            rep.errors.push(format!(
                "inode {ino} reachable twice ({path}) — directory cycle or hardlink"
            ));
            continue;
        }
        let node = match read_inode(dev, sb, ino) {
            Ok(n) => n,
            Err(e) => {
                rep.errors.push(format!("inode {ino} unreadable: {e}"));
                continue;
            }
        };
        if node.mode == 0 {
            rep.errors.push(format!(
                "dirent points at inode {ino} ({path}) but inode is free — orphan reference"
            ));
            continue;
        }

        // mark this inode's blocks
        for b in inode_blocks(dev, &node)? {
            if !seen_blocks.insert(b) {
                rep.errors.push(format!(
                    "block {b} shared by two inodes (at {path}) — aliasing corruption"
                ));
            }
        }

        if node.is_dir() {
            rep.dirs += 1;
            // "." and ".." sanity
            let ents = dir_read(dev, &node)?;
            let dot = ents.iter().find(|d| d.name_str() == ".");
            let dotdot = ents.iter().find(|d| d.name_str() == "..");
            match dot {
                None => rep.errors.push(format!("{path}/ missing '.'")),
                Some(d) if d.ino != ino => rep.errors.push(format!(
                    "{path}/ '.' points at {} not {}",
                    d.ino, ino
                )),
                _ => {}
            }
            match dotdot {
                None => rep.errors.push(format!("{path}/ missing '..'")),
                Some(d) if d.ino != parent => rep.errors.push(format!(
                    "{path}/ '..' points at {} but parent is {} — nlink/parent drift",
                    d.ino, parent
                )),
                _ => {}
            }

            for d in &ents {
                if d.ino == 0 {
                    continue;
                }
                let name = d.name_str();
                if name == "." || name == ".." {
                    continue;
                }
                let child_path = if path.is_empty() {
                    name.clone()
                } else {
                    format!("{path}/{name}")
                };
                // child type must match dirent file_type
                if let Ok(child) = read_inode(dev, sb, d.ino) {
                    let claimed_dir = d.file_type & S_IFDIR != 0;
                    if claimed_dir != child.is_dir() {
                        rep.errors.push(format!(
                            "{child_path}: dirent says {} but inode says {}",
                            if claimed_dir { "dir" } else { "file" },
                            if child.is_dir() { "dir" } else { "file" }
                        ));
                    }
                }
                queue.push_back((d.ino, child_path, ino));
            }
        } else {
            rep.files += 1;
        }
    }

    // ── 2. scan bitmap, compare against reachable set ──
    let bm = read_bitmap(dev, sb)?;
    for b in 0..sb.total_blocks {
        let idx = (b / 8) as usize;
        let bit = (b % 8) as u8;
        let marked = idx < bm.len() && (bm[idx] & (1 << bit)) != 0;
        let reachable = seen_blocks.contains(&b);
        // metadata region is always marked
        let data_start = (sb.inode_start + sb.inode_blocks) as u64;
        let is_meta = b < data_start;
        if marked && !reachable && !is_meta {
            rep.orphan_blocks += 1;
            rep.warnings.push(format!("block {b} marked used but reachable from nothing (leak)"));
        }
        if !marked && reachable {
            rep.errors.push(format!(
                "block {b} is in use but bitmap says FREE — double-alloc waiting to happen"
            ));
        }
    }

    // ── 3. free counters ──
    let bitmap_used = (0..sb.total_blocks)
        .filter(|&b| {
            let idx = (b / 8) as usize;
            let bit = (b % 8) as u8;
            idx < bm.len() && (bm[idx] & (1 << bit)) != 0
        })
        .count() as u64;
    let actual_free = sb.total_blocks - bitmap_used;
    if actual_free != sb.free_blocks {
        rep.free_mismatch = true;
        rep.errors.push(format!(
            "superblock says {} free, bitmap says {} free — counter drift",
            sb.free_blocks, actual_free
        ));
    }

    // ── 4. inode counter ──
    let mut live_inos = 0u32;
    for ino in 1..=sb.inode_count {
        if let Ok(n) = read_inode(dev, sb, ino) {
            if n.mode != 0 {
                live_inos += 1;
            }
        }
    }
    let expected_free_inodes = sb.inode_count - live_inos;
    if expected_free_inodes != sb.free_inodes as u32 {
        rep.warnings.push(format!(
            "inode free counter: superblock={}, actual={}",
            sb.free_inodes, expected_free_inodes
        ));
    }

    rep.used_blocks = seen_blocks.len();
    Ok(rep)
}

/// collect every data block an inode owns
fn inode_blocks(dev: &mut BlockDev, node: &Inode) -> Result<Vec<u64>, String> {
    let mut out = Vec::new();
    let nblocks = node.blocks;
    if nblocks == 0 {
        return Ok(out);
    }
    for lb in 0..nblocks.max((node.size.div_ceil(BLOCK_SIZE as u64)) as u32) {
        let b = bmap(dev, node, lb)?;
        if b != 0 {
            out.push(b as u64);
        }
    }
    if node.indirect != 0 {
        out.push(node.indirect as u64);
    }
    Ok(out)
}

// ───────────────────────── offline tools ─────────────────────────

/// recursively list a path inside the image (no mount needed)
pub fn ls(dev: &mut BlockDev, sb: &Superblock, path: &str) -> Result<Vec<(String, u64, bool)>, String> {
    let ino = path_lookup(dev, sb, path)?.ok_or_else(|| format!("{path} not found"))?;
    let node = read_inode(dev, sb, ino)?;
    if !node.is_dir() {
        return Err(format!("{path} is not a directory"));
    }
    let mut out = Vec::new();
    for d in dir_read(dev, &node)? {
        if d.ino == 0 {
            continue;
        }
        let name = d.name_str();
        if name == "." || name == ".." {
            continue;
        }
        let child = read_inode(dev, sb, d.ino)?;
        out.push((name, child.size, child.is_dir()));
    }
    out.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0))); // dirs first
    Ok(out)
}

/// read a whole file out of the image (no mount needed)
pub fn cat(dev: &mut BlockDev, sb: &Superblock, path: &str) -> Result<Vec<u8>, String> {
    let ino = path_lookup(dev, sb, path)?.ok_or_else(|| format!("{path} not found"))?;
    let node = read_inode(dev, sb, ino)?;
    if node.is_dir() {
        return Err(format!("{path} is a directory"));
    }
    let mut buf = vec![0u8; node.size as usize];
    let n = file_read(dev, &node, 0, &mut buf)?;
    buf.truncate(n);
    Ok(buf)
}
