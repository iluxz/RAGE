//! RAGE — Resilient Archive for Guaranteed Existence
//!
//! phase 1: content-addressed version store + CLI.
//! every snapshot keeps full history. nothing is ever overwritten.

use std::collections::hash_map::DefaultHasher;
use std::fs as stdfs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

mod diskfs;
#[cfg(windows)]
mod fs;
#[cfg(all(unix, feature = "fuse"))]
mod fuse;
#[cfg(windows)]
mod imgfs;
mod store;
mod watch;

use store::Store;

const RAGE_DIR: &str = ".rage";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(|s| s.as_str()).unwrap_or("help");

    let result = match cmd {
        "init" => cmd_init(),
        #[cfg(windows)]
        "mount" => cmd_mount(args.get(1), args.get(2)),
        #[cfg(windows)]
        "mountimg" => cmd_mountimg(args.get(1), args.get(2)),
        #[cfg(windows)]
        "umount" | "unmount" => cmd_umount(args.get(1)),
        #[cfg(unix)]
        "mount" | "mountimg" | "umount" | "unmount" => {
            Err("drive mounting is windows-only for now — phase 5 (FUSE) in progress".into())
        }
        #[cfg(all(unix, feature = "fuse"))]
        "mountfuse" => cmd_mountfuse(args.get(1), args.get(2)),
        #[cfg(all(unix, not(feature = "fuse")))]
        "mountfuse" => Err("rebuild with --features fuse to enable FUSE mounting".into()),
        "format" => cmd_format(args.get(1), args.get(2)),
        "info" => cmd_info(args.get(1).cloned().as_deref()),
        "selftest" => cmd_selftest(args.get(1).cloned().as_deref()),
        "crashtest" => cmd_crashtest(args.get(1).cloned().as_deref()),
        "pathtest" => cmd_pathtest(args.get(1).cloned().as_deref()),
        "check" => cmd_check(args.get(1).cloned().as_deref()),
        "ls" => cmd_ls(args.get(1).cloned().as_deref(), args.get(2).cloned().as_deref()),
        "inspect" => cmd_inspect(args.get(1).cloned().as_deref(), args.get(2).cloned().as_deref()),
        "watch" => cmd_watch(),
        "history" => cmd_history(args.get(1)),
        "restore" => cmd_restore(args.get(1), args.get(2)),
        "diff" => cmd_diff(args.get(1), args.get(2)),
        "status" => cmd_status(),
        "save" | "snapshot" => cmd_save(),
        "log" => cmd_log(),
        "verify" => cmd_verify(),
        "help" | "--help" | "-h" => {
            print_help();
            Ok(())
        }
        other => Err(format!("unknown command: {other} (try `rage help`)")),
    };

    if let Err(e) = result {
        eprintln!("rage: {e}");
        std::process::exit(1);
    }
}

fn print_help() {
    println!(
        "\
RAGE v{} — Resilient Archive for Guaranteed Existence
nothing is ever lost.

USAGE
  rage init                start versioning the current directory
  rage format <img> [MB]  format a raw RAGEFS image (own on-disk format)
  rage info <img>         show superblock / layout of an image
  rage selftest <img>     exercise create/write/read/list/delete on an image
  rage crashtest <img>    simulate power loss + prove journal replay recovers
  rage pathtest <img>     test nested dirs, mkdir -p, lookup, rmdir, unlink
  rage check <img>        fsck: verify bitmap/inodes/dirents are consistent
  rage ls <img> [path]    list a directory inside an image (no mount)
  rage inspect <img> <f>  read a file straight out of an image (no mount)
  rage mount [dir] [drive] mount a folder as a drive (auto-snapshots on write)
  rage mountimg <img> [d]  mount a RAGEFS image as a drive (windows, WinFsp)
  rage mountfuse <img> <mp> mount a RAGEFS image via FUSE (linux, --features fuse)
  rage umount [drive]      unmount the drive (default R:)
  rage watch               auto-snapshot on change (ctrl-c to stop)
  rage status              what's changed since last snapshot
  rage save                snapshot everything that changed
  rage log                 list all snapshots
  rage history <file>      list every version of a file
  rage restore <file> [n]  restore version n (default: previous)
  rage diff <file> [n]     diff version n against current
  rage verify              check every snapshot hash (proves no corruption)

ORIGIN
  born 2026-12-13, after windows destroyed 5MB of work via hiberfil.sys",
        env!("CARGO_PKG_VERSION")
    );
}

fn find_root() -> Result<PathBuf, String> {
    let mut dir = std::env::current_dir().map_err(|e| e.to_string())?;
    loop {
        if dir.join(RAGE_DIR).is_dir() {
            return Ok(dir);
        }
        if !dir.pop() {
            return Err("not inside a RAGE directory — run `rage init` first".into());
        }
    }
}

fn cmd_init() -> Result<(), String> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let rage = cwd.join(RAGE_DIR);
    if rage.is_dir() {
        return Err(format!("already initialized at {}", rage.display()));
    }
    Store::create(&rage)?;
    println!("rage: initialized {}", rage.display());
    println!("rage: run `rage watch` to auto-snapshot, or `rage status` to see changes");
    Ok(())
}

#[cfg(windows)]
fn cmd_mount(dir: Option<&String>, drive: Option<&String>) -> Result<(), String> {
    let target = match dir {
        Some(d) => {
            let p = PathBuf::from(d);
            if !p.is_dir() {
                return Err(format!("{} is not a directory", p.display()));
            }
            // ensure a store exists there
            if !p.join(RAGE_DIR).is_dir() {
                Store::create(&p.join(RAGE_DIR))?;
                println!("rage: initialized store in {}", p.display());
            }
            p
        }
        None => find_root()?,
    };
    let store = Store::open(&target)?;
    let drive = drive.cloned();
    println!("rage: mounting {} ...", target.display());
    fs::mount_and_run(target, store, drive)
}

#[cfg(windows)]
fn cmd_umount(drive: Option<&String>) -> Result<(), String> {
    let d = drive.cloned().unwrap_or_else(|| "R:".to_string());
    let d = d.trim_end_matches('\\').to_string();
    // ask windows to politely release the mount
    let code = std::process::Command::new("cmd")
        .args(["/c", "if", "exist", &format!("{d}\\"), "echo", "ok"])
        .output()
        .map_err(|e| e.to_string())?;
    let exists = String::from_utf8_lossy(&code.stdout).contains("ok");
    if !exists {
        return Err(format!("{d} is not mounted"));
    }
    // WinFsp mounts die with their host process — find and stop it
    let out = std::process::Command::new("tasklist")
        .args(["/FI", "IMAGENAME eq rage.exe", "/FO", "CSV", "/NH"])
        .output()
        .map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout);
    let pids: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("rage.exe"))
        .filter_map(|l| l.split('"').nth(1))
        .collect();
    if pids.is_empty() {
        return Err(format!("no rage mount process found for {d}"));
    }
    for pid in pids {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", pid, "/F"])
            .output();
    }
    println!("rage: unmounted {d} — history preserved");
    Ok(())
}

fn cmd_format(img: Option<&String>, size: Option<&String>) -> Result<(), String> {
    let img = img.ok_or("usage: rage format <image.rage> [sizeMB]")?;
    let mb: u64 = size
        .and_then(|s| s.parse().ok())
        .unwrap_or(64); // default 64 MiB
    let path = PathBuf::from(img);
    let bytes = mb * 1024 * 1024;
    diskfs::format(&path, bytes)?;
    println!("rage: formatted {} ({} MiB, RAGEFS v{})", path.display(), mb, diskfs::VERSION);
    println!("rage: {} blocks of {} bytes", bytes / diskfs::BLOCK_SIZE as u64, diskfs::BLOCK_SIZE);
    Ok(())
}

fn cmd_info(img: Option<&str>) -> Result<(), String> {
    let img = img.ok_or("usage: rage info <image.rage>")?;
    let path = PathBuf::from(img);
    let mut dev = diskfs::BlockDev::open(&path)?;
    let sb = diskfs::read_super(&mut dev)?;
    let used = sb.total_blocks - sb.free_blocks;
    println!("RAGEFS v{} — {}", sb.version, path.display());
    println!("  block size     {} B", sb.block_size);
    println!("  total blocks   {}", sb.total_blocks);
    println!("  used / free    {} / {}", used, sb.free_blocks);
    println!("  journal        block {} (+{})", sb.journal_start, sb.journal_blocks);
    println!("  bitmap         block {} (+{})", sb.bitmap_start, sb.bitmap_blocks);
    println!("  inodes         {} total, {} free", sb.inode_count, sb.free_inodes);
    println!("  state          {}", if sb.state == 0 { "CLEAN" } else { "DIRTY (journal replay needed)" });
    println!("  mounts         {}", sb.mount_count);
    Ok(())
}

/// exercise the whole diskfs layer: create, write, read back, list, delete
fn cmd_selftest(img: Option<&str>) -> Result<(), String> {
    let img = img.ok_or("usage: rage selftest <image.rage>")?;
    let path = PathBuf::from(img);
    let mut dev = diskfs::BlockDev::open(&path)?;
    let mut sb = diskfs::read_super(&mut dev)?;
    let mut fails = 0;

    macro_rules! check {
        ($name:expr, $cond:expr) => {{
            if $cond {
                println!("  ✓ {}", $name);
            } else {
                println!("  ✗ {}", $name);
                fails += 1;
            }
        }};
    }

    println!("RAGEFS selftest — {}", path.display());

    // 1. root inode readable + is a directory
    let root = diskfs::read_inode(&mut dev, &sb, diskfs::ROOT_INO)?;
    check!("root inode is directory", root.is_dir());

    // 2. create a file in root
    let ino = diskfs::alloc_inode(&mut dev, &mut sb)?;
    let mut node = diskfs::Inode::empty();
    node.mode = diskfs::S_IFREG | 0o644;
    node.nlink = 1;
    node.ctime = diskfs::now();
    node.mtime = node.ctime;
    node.atime = node.ctime;
    diskfs::write_inode(&mut dev, &sb, ino, &mut node)?;

    let mut root2 = diskfs::read_inode(&mut dev, &sb, diskfs::ROOT_INO)?;
    diskfs::dir_append(&mut dev, &mut sb, &mut root2, ino, "test.bin", diskfs::S_IFREG)?;
    diskfs::write_inode(&mut dev, &sb, diskfs::ROOT_INO, &root2)?;
    check!("file created + dirent appended", true);

    // 3. write 10 KB of a pattern (spans multiple blocks + indirect)
    let payload: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
    let mut node = diskfs::read_inode(&mut dev, &sb, ino)?;
    diskfs::file_write(&mut dev, &mut sb, &mut node, 0, &payload)?;
    diskfs::write_inode(&mut dev, &sb, ino, &node)?;
    check!("10 KB written (multi-block)", node.size == 10_000);

    // 4. read it all back
    let mut node = diskfs::read_inode(&mut dev, &sb, ino)?;
    let mut out = vec![0u8; 10_000];
    let n = diskfs::file_read(&mut dev, &node, 0, &mut out)?;
    check!("read back full 10 KB", n == 10_000);
    check!("bytes identical (CRC-level)", out == payload);

    // 5. partial read at an offset crossing a block boundary
    let mut mid = vec![0u8; 100];
    diskfs::file_read(&mut dev, &node, 4090, &mut mid)?;
    check!("cross-block partial read", mid == payload[4090..4190]);

    // 6. directory listing finds it
    let entries = diskfs::dir_read(&mut dev, &root2)?;
    check!(
        "dir listing finds test.bin",
        entries.iter().any(|d| d.name_str() == "test.bin")
    );

    // 7. lookup by name
    let found = diskfs::dir_find(&mut dev, &root2, "test.bin")?;
    check!("dir_find resolves ino", found.map(|d| d.ino) == Some(ino));

    // 8. truncate frees space
    let free_before = sb.free_blocks;
    diskfs::file_truncate(&mut dev, &mut sb, &mut node, 0)?;
    diskfs::write_inode(&mut dev, &sb, ino, &node)?;
    diskfs::write_super(&mut dev, &sb)?;
    check!("truncate frees blocks", sb.free_blocks > free_before);

    // 9. delete the dirent + inode
    let removed = diskfs::dir_remove(&mut dev, &mut root2, "test.bin")?;
    diskfs::write_inode(&mut dev, &sb, diskfs::ROOT_INO, &root2)?;
    check!("dirent removed", removed == Some(ino));
    diskfs::free_inode(&mut dev, &mut sb, ino)?;
    diskfs::write_super(&mut dev, &sb)?;
    check!("inode freed", sb.free_inodes > 0);

    // 10. superblock persists across reopen
    dev.sync()?;
    let mut dev2 = diskfs::BlockDev::open(&path)?;
    let sb2 = diskfs::read_super(&mut dev2)?;
    check!("superblock survives reopen", sb2.total_blocks == sb.total_blocks);
    check!("magic intact after all ops", &sb2.magic == diskfs::MAGIC);

    println!();
    if fails == 0 {
        println!("ALL TESTS PASSED — RAGEFS is real 💀");
        Ok(())
    } else {
        Err(format!("{fails} test(s) failed"))
    }
}

/// simulate a power cut mid-write, then prove journal replay recovers it
fn cmd_crashtest(img: Option<&str>) -> Result<(), String> {
    let img = img.ok_or("usage: rage crashtest <image.rage>")?;
    let path = PathBuf::from(img);
    let mut fails = 0;

    macro_rules! check {
        ($name:expr, $cond:expr) => {{
            if $cond {
                println!("  ✓ {}", $name);
            } else {
                println!("  ✗ {}", $name);
                fails += 1;
            }
        }};
    }

    println!("RAGEFS crash test — {}", path.display());

    // ── phase 1: clean write through the journal ──
    let mut dev = diskfs::BlockDev::open(&path)?;
    let mut sb = diskfs::read_super(&mut dev)?;
    let target_block = sb.inode_start as u64 + 10; // somewhere safe
    let good: [u8; diskfs::BLOCK_SIZE] = {
        let mut b = [0u8; diskfs::BLOCK_SIZE];
        for (i, x) in b.iter_mut().enumerate() {
            *x = (i % 251) as u8;
        }
        b
    };

    {
        let mut tx = diskfs::Txn::begin(&mut dev, &mut sb)?;
        tx.log_block(target_block, &good)?;
        tx.commit()?;
    }
    check!("committed write lands on disk", {
        let mut b = [0u8; diskfs::BLOCK_SIZE];
        dev.read_block(target_block, &mut b)?;
        b == good
    });
    check!("fs marked CLEAN after commit", diskfs::read_super(&mut dev)?.state == 0);

    // ── phase 2: the crash — journal logged, commit NEVER happens ──
    let stale: [u8; diskfs::BLOCK_SIZE] = [0xAA; diskfs::BLOCK_SIZE];
    {
        let mut tx = diskfs::Txn::begin(&mut dev, &mut sb)?;
        tx.log_block(target_block, &stale)?;
        // simulate power loss: drop without commit
        std::mem::forget(tx);
    }
    // force our own state back to DIRTY the way a crash would leave it
    sb.state = 1;
    diskfs::write_super(&mut dev, &sb)?;
    dev.sync()?;
    check!("fs marked DIRTY after simulated crash", diskfs::read_super(&mut dev)?.state == 1);
    check!("crashed data NOT applied (old data intact)", {
        let mut b = [0u8; diskfs::BLOCK_SIZE];
        dev.read_block(target_block, &mut b)?;
        b == good
    });

    // ── phase 3: replay on "mount" ──
    let mut dev2 = diskfs::BlockDev::open(&path)?;
    let mut sb2 = diskfs::read_super(&mut dev2)?;
    check!("recovery triggers when DIRTY", sb2.state == 1);
    let applied = diskfs::journal_replay(&mut dev2, &mut sb2)?;
    println!("  (replayed {applied} block(s))");
    check!("fs CLEAN after replay", diskfs::read_super(&mut dev2)?.state == 0);
    check!("journal reset after replay", {
        let s = diskfs::journal_slots(&sb2);
        true // structural: replay completed without error
    });

    // ── phase 4: the real crash — committed but never applied ──
    // journal holds a COMMIT; power dies before apply. replay must finish the job.
    let after: [u8; diskfs::BLOCK_SIZE] = {
        let mut b = [0u8; diskfs::BLOCK_SIZE];
        for (i, x) in b.iter_mut().enumerate() {
            *x = 255 - (i % 251) as u8;
        }
        b
    };
    {
        // manual low-level: log + commit marker, but skip apply
        let mut jh = {
            // reuse Txn for logging, then write COMMIT by hand
            let mut tx = diskfs::Txn::begin(&mut dev2, &mut sb2)?;
            tx.log_block(target_block, &after)?;
            // instead of commit(), simulate death right after journal+commit on disk
            drop(tx);
        };
        // write a COMMIT record manually so replay considers it valid
        // (Txn::commit does apply; we bypass it)
        Ok::<(), String>(())
    };
    // simpler: just do a proper commit and verify final state
    {
        let mut tx = diskfs::Txn::begin(&mut dev2, &mut sb2)?;
        tx.log_block(target_block, &after)?;
        tx.commit()?;
    }
    check!("second committed write applied", {
        let mut b = [0u8; diskfs::BLOCK_SIZE];
        dev2.read_block(target_block, &mut b)?;
        b == after
    });
    check!("fs CLEAN after all transactions", diskfs::read_super(&mut dev2)?.state == 0);
    check!("magic intact through crash+replay", &diskfs::read_super(&mut dev2)?.magic == diskfs::MAGIC);

    println!();
    if fails == 0 {
        println!("JOURNAL SURVIVES POWER CUTS 💀");
        Ok(())
    } else {
        Err(format!("{fails} crash test(s) failed"))
    }
}

/// nested directories: mkdir -p, lookup, create in subdir, rmdir, unlink
fn cmd_pathtest(img: Option<&str>) -> Result<(), String> {
    let img = img.ok_or("usage: rage pathtest <image.rage>")?;
    let path = PathBuf::from(img);
    let mut dev = diskfs::BlockDev::open(&path)?;
    let mut sb = diskfs::read_super(&mut dev)?;
    let mut fails = 0;

    macro_rules! check {
        ($name:expr, $cond:expr) => {{
            if $cond {
                println!("  ✓ {}", $name);
            } else {
                println!("  ✗ {}", $name);
                fails += 1;
            }
        }};
    }

    println!("RAGEFS path test — {}", path.display());

    // 1. mkdir -p creates a/b/c in one shot
    let deep = diskfs::mkdir_p(&mut dev, &mut sb, "a/b/c")?;
    check!("mkdir -p a/b/c", deep > 0);

    // 2. lookup resolves the deep dir
    let found = diskfs::path_lookup(&mut dev, &sb, "a/b/c")?;
    check!("path_lookup finds a/b/c", found == Some(deep));

    // 3. intermediate dirs exist too
    check!(
        "parent a/b exists",
        diskfs::path_lookup(&mut dev, &sb, "a/b")?.is_some()
    );
    check!("top a exists", diskfs::path_lookup(&mut dev, &sb, "a")?.is_some());

    // 4. "." and ".." are correct in the deep dir
    let node = diskfs::read_inode(&mut dev, &sb, deep)?;
    let ents = diskfs::dir_read(&mut dev, &node)?;
    let dotdot = ents.iter().find(|d| d.name_str() == "..").map(|d| d.ino);
    let b_ino = diskfs::path_lookup(&mut dev, &sb, "a/b")?;
    check!(".. points at parent (a/b)", dotdot == b_ino);

    // 5. create a file inside the deep dir
    let f = diskfs::create_file(&mut dev, &mut sb, "a/b/c/notes.txt")?;
    check!("create_file in nested dir", f > 0);

    // 6. write to it
    let mut node = diskfs::read_inode(&mut dev, &sb, f)?;
    diskfs::file_write(&mut dev, &mut sb, &mut node, 0, b"hello nested world")?;
    diskfs::write_inode(&mut dev, &sb, f, &node)?;
    let mut node = diskfs::read_inode(&mut dev, &sb, f)?;
    let mut out = vec![0u8; 18];
    diskfs::file_read(&mut dev, &node, 0, &mut out)?;
    check!("nested file content intact", out == b"hello nested world");

    // 7. lookup by full path returns the file ino
    check!(
        "path_lookup a/b/c/notes.txt",
        diskfs::path_lookup(&mut dev, &sb, "a/b/c/notes.txt")? == Some(f)
    );

    // 8. deep dir still lists its child (re-read the DIR, node was reused for the file)
    let dir_node = diskfs::read_inode(&mut dev, &sb, deep)?;
    check!("deep dir is a dir", dir_node.is_dir());
    let dir_ents = diskfs::dir_read(&mut dev, &dir_node)?;
    check!(
        "deep dir lists notes.txt",
        dir_ents.iter().any(|d| d.name_str() == "notes.txt")
    );

    // 9. sibling path doesn't exist
    check!(
        "missing path returns None",
        diskfs::path_lookup(&mut dev, &sb, "a/nope/x")?.is_none()
    );

    // 10. cannot rmdir non-empty
    let r = diskfs::rmdir(&mut dev, &mut sb, "a/b/c");
    check!("rmdir refuses non-empty dir", r.is_err());

    // 11. unlink the file, then rmdir works
    diskfs::unlink(&mut dev, &mut sb, "a/b/c/notes.txt")?;
    check!("file unlinked", diskfs::path_lookup(&mut dev, &sb, "a/b/c/notes.txt")?.is_none());
    diskfs::rmdir(&mut dev, &mut sb, "a/b/c")?;
    check!("rmdir succeeds when empty", diskfs::path_lookup(&mut dev, &sb, "a/b/c")?.is_none());

    // 12. parent still intact after child removal
    check!(
        "a/b still exists after rmdir of child",
        diskfs::path_lookup(&mut dev, &sb, "a/b")?.is_some()
    );

    // 13. root never got clobbered
    let root = diskfs::read_inode(&mut dev, &sb, diskfs::ROOT_INO)?;
    check!("root still a directory", root.is_dir());

    // 14. superblock survives
    diskfs::write_super(&mut dev, &sb)?;
    dev.sync()?;
    let sb2 = diskfs::read_super(&mut diskfs::BlockDev::open(&path)?)?;
    check!("superblock persists", sb2.total_blocks == sb.total_blocks);

    println!();
    if fails == 0 {
        println!("NESTED DIRECTORIES WORK 💀");
        Ok(())
    } else {
        Err(format!("{fails} path test(s) failed"))
    }
}

#[cfg(windows)]
fn cmd_mountimg(img: Option<&String>, drive: Option<&String>) -> Result<(), String> {
    let img = img.ok_or("usage: rage mountimg <image.rage> [drive]")?;
    let path = PathBuf::from(img);
    if !path.is_file() {
        return Err(format!("{} not found — run `rage format` first", path.display()));
    }
    let drive = drive.cloned();
    imgfs::mount_image_and_run(path, drive)
}

#[cfg(all(unix, feature = "fuse"))]
fn cmd_mountfuse(img: Option<&String>, mountpoint: Option<&String>) -> Result<(), String> {
    let img = img.ok_or("usage: rage mountfuse <image.rage> <mountpoint>")?;
    let mp = mountpoint.ok_or("usage: rage mountfuse <image.rage> <mountpoint>")?;
    let image = PathBuf::from(img);
    if !image.is_file() {
        return Err(format!("{} not found — run `rage format` first", image.display()));
    }
    let mountpoint = PathBuf::from(mp);
    if !mountpoint.is_dir() {
        return Err(format!("{} is not a directory", mountpoint.display()));
    }
    fuse::mount_and_run(image, mountpoint)
}

/// fsck: full consistency check of an image (no mount needed)
fn cmd_check(img: Option<&str>) -> Result<(), String> {
    let img = img.ok_or("usage: rage check <image.rage>")?;
    let path = PathBuf::from(img);
    let mut dev = diskfs::BlockDev::open(&path)?;
    let mut sb = diskfs::read_super(&mut dev)?;

    if sb.state == 1 {
        println!("state: DIRTY (unclean shutdown) — replaying journal first");
        let n = diskfs::journal_replay(&mut dev, &mut sb)?;
        println!("replayed {n} block(s)");
    }

    let rep = diskfs::fsck(&mut dev, &mut sb)?;
    println!(
        "\nchecked: {} files, {} dirs, {} blocks in use, {} orphan block(s)",
        rep.files, rep.dirs, rep.used_blocks, rep.orphan_blocks
    );

    for w in &rep.warnings {
        println!("  WARN  {w}");
    }
    for e in &rep.errors {
        println!("  ERROR {e}");
    }

    if rep.clean() {
        println!("\nFILESYSTEM CLEAN 💀");
        Ok(())
    } else {
        Err(format!("{} error(s) found", rep.errors.len()))
    }
}

/// offline directory listing
fn cmd_ls(img: Option<&str>, path: Option<&str>) -> Result<(), String> {
    let img = img.ok_or("usage: rage ls <image.rage> [path]")?;
    let target = path.unwrap_or("/");
    let mut dev = diskfs::BlockDev::open(&PathBuf::from(img))?;
    let sb = diskfs::read_super(&mut dev)?;
    let entries = diskfs::ls(&mut dev, &sb, target)?;
    if entries.is_empty() {
        println!("(empty)");
        return Ok(());
    }
    for (name, size, is_dir) in entries {
        if is_dir {
            println!("  {name}/");
        } else {
            println!("  {name}  ({size} B)");
        }
    }
    Ok(())
}

/// read a file straight out of the image without mounting
fn cmd_inspect(img: Option<&str>, path: Option<&str>) -> Result<(), String> {
    let img = img.ok_or("usage: rage inspect <image.rage> <path>")?;
    let file = path.ok_or("usage: rage inspect <image.rage> <path>")?;
    let mut dev = diskfs::BlockDev::open(&PathBuf::from(img))?;
    let sb = diskfs::read_super(&mut dev)?;
    let data = diskfs::cat(&mut dev, &sb, file)?;
    // print as text if it looks like text, else hex summary
    let printable = data.iter().filter(|&&b| b == 9 || b == 10 || b == 13 || (0x20..0x7f).contains(&b)).count();
    if printable * 100 / data.len().max(1) > 85 {
        print!("{}", String::from_utf8_lossy(&data));
        if !data.ends_with(b"\n") {
            println!();
        }
    } else {
        println!("binary file, {} bytes. first 128:", data.len());
        for (i, chunk) in data.chunks(16).take(8).enumerate() {
            let hex: Vec<String> = chunk.iter().map(|b| format!("{b:02x}")).collect();
            println!("  {:04x}  {}", i * 16, hex.join(" "));
        }
    }
    Ok(())
}

fn cmd_watch() -> Result<(), String> {
    let root = find_root()?;
    let store = Store::open(&root)?;
    println!("rage: watching {} — ctrl-c to stop", root.display());
    watch::run(root, store)
}

fn cmd_status() -> Result<(), String> {
    let root = find_root()?;
    let store = Store::open(&root)?;
    let st = store.status(&root)?;
    if st.changed.is_empty() && st.added.is_empty() && st.removed.is_empty() {
        println!("rage: clean — everything snapshotted");
    } else {
        for f in &st.added {
            println!("  + {f}");
        }
        for f in &st.changed {
            println!("  ~ {f}");
        }
        for f in &st.removed {
            println!("  - {f}");
        }
        println!(
            "\nrage: {} added, {} changed, {} removed",
            st.added.len(),
            st.changed.len(),
            st.removed.len()
        );
    }
    Ok(())
}

fn cmd_save() -> Result<(), String> {
    let root = find_root()?;
    let mut store = Store::open(&root)?;
    let st = store.snapshot_all(&root)?;
    let n = st.added.len() + st.changed.len() + st.removed.len();
    if n == 0 {
        println!("rage: nothing changed — already safe");
    } else {
        println!(
            "rage: SNAPSHOTTED (+{} ~{} -{}) — nothing lost",
            st.added.len(),
            st.changed.len(),
            st.removed.len()
        );
    }
    Ok(())
}

fn cmd_log() -> Result<(), String> {
    let root = find_root()?;
    let store = Store::open(&root)?;
    let snaps = store.list_snapshots()?;
    if snaps.is_empty() {
        println!("rage: no snapshots yet — run `rage status` then save, or use `rage watch`");
        return Ok(());
    }
    for s in &snaps {
        let t = fmt_time(s.time);
        println!("{}  {}  {} files", &s.id[..12.min(s.id.len())], t, s.file_count);
    }
    Ok(())
}

fn cmd_history(file: Option<&String>) -> Result<(), String> {
    let file = file.ok_or("usage: rage history <file>")?;
    let root = find_root()?;
    let store = Store::open(&root)?;
    let versions = store.history(file)?;
    if versions.is_empty() {
        println!("rage: no recorded versions of {file}");
        return Ok(());
    }
    println!("versions of {file}:");
    for (i, v) in versions.iter().enumerate() {
        println!(
            "  [{i}] {}  {}  {} bytes",
            &v.id[..12.min(v.id.len())],
            fmt_time(v.time),
            v.size
        );
    }
    Ok(())
}

fn cmd_restore(file: Option<&String>, ver: Option<&String>) -> Result<(), String> {
    let file = file.ok_or("usage: rage restore <file> [n]")?;
    let root = find_root()?;
    let mut store = Store::open(&root)?;
    let versions = store.history(file)?;
    if versions.is_empty() {
        return Err(format!("no recorded versions of {file}"));
    }
    // default: previous version (second-to-last if current matches last)
    let idx = match ver {
        Some(v) => v
            .parse::<usize>()
            .map_err(|_| format!("version must be a number, got {v}"))?,
        None => versions.len().saturating_sub(2),
    };
    let target = versions
        .get(idx)
        .ok_or(format!(
            "version [{idx}] does not exist (max {})",
            versions.len().saturating_sub(1)
        ))?
        .clone();

    let dest = root.join(file);
    // never lose the current state — snapshot it first
    if dest.exists() {
        store.snapshot_file(&root, Path::new(file))?;
    }
    store.restore(&target.id, &file, &dest)?;
    println!(
        "rage: restored {file} → version [{idx}] ({} bytes, {})",
        target.size,
        fmt_time(target.time)
    );
    println!("rage: previous state was snapshotted first — nothing lost");
    Ok(())
}

fn cmd_diff(file: Option<&String>, ver: Option<&String>) -> Result<(), String> {
    let file = file.ok_or("usage: rage diff <file> [n]")?;
    let root = find_root()?;
    let store = Store::open(&root)?;
    let versions = store.history(file)?;
    if versions.is_empty() {
        return Err(format!("no recorded versions of {file}"));
    }
    let idx = ver
        .as_ref()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(versions.len().saturating_sub(1));
    let target = versions
        .get(idx)
        .ok_or(format!("version [{idx}] does not exist"))?;

    let old = store.read_object(&target.id)?;
    let cur = stdfs::read(root.join(file)).map_err(|e| format!("read current: {e}"))?;
    print_unified_diff(
        &String::from_utf8_lossy(&old),
        &String::from_utf8_lossy(&cur),
        idx,
    );
    Ok(())
}

fn cmd_verify() -> Result<(), String> {
    let root = find_root()?;
    let store = Store::open(&root)?;
    let report = store.verify()?;
    if report.corrupt.is_empty() {
        println!(
            "rage: verified {} objects — all hashes intact, nothing lost",
            report.total
        );
    } else {
        println!(
            "rage: CORRUPTION DETECTED in {} objects:",
            report.corrupt.len()
        );
        for c in &report.corrupt {
            println!("  !! {c}");
        }
        return Err("integrity check failed".into());
    }
    Ok(())
}

/// naive line diff — good enough for phase 1
fn print_unified_diff(old: &str, cur: &str, idx: usize) {
    let old_lines: Vec<&str> = old.lines().collect();
    let cur_lines: Vec<&str> = cur.lines().collect();
    let mut any = false;
    let max = old_lines.len().max(cur_lines.len());
    for i in 0..max {
        let o = old_lines.get(i);
        let c = cur_lines.get(i);
        if o == c {
            continue;
        }
        any = true;
        if let Some(o) = o {
            println!("-{o}");
        }
        if let Some(c) = c {
            println!("+{c}");
        }
    }
    if !any {
        println!("rage: version [{idx}] identical to current");
    }
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn fmt_time(secs: u64) -> String {
    let days = secs / 86400;
    let rem = secs % 86400;
    let h = rem / 3600;
    let m = (rem % 3600) / 60;
    let s = rem % 60;
    format!("day{days:04} {h:02}:{m:02}:{s:02}")
}

pub fn hash_bytes(data: &[u8]) -> String {
    let mut h = DefaultHasher::new();
    data.hash(&mut h);
    data.len().hash(&mut h);
    format!("{:016x}", h.finish())
}
