//! auto-snapshot watcher — polls for changes, snapshots when things move
//!
//! phase 1 uses polling (portable, no dep). phase 2 swaps to notify/inotify.

use crate::store::Store;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

static STOP: AtomicBool = AtomicBool::new(false);

pub fn run(root: PathBuf, mut store: Store) -> Result<(), String> {
    let _running = Arc::new(AtomicBool::new(true));
    install_ctrlc();

    let interval = Duration::from_secs(2);
    let mut last_state = fingerprint(&root);

    while !STOP.load(Ordering::SeqCst) {
        std::thread::sleep(interval);
        if STOP.load(Ordering::SeqCst) {
            break;
        }
        let now = fingerprint(&root);
        if now != last_state {
            match store.snapshot_all(&root) {
                Ok(st) => {
                    let n = st.added.len() + st.changed.len() + st.removed.len();
                    if n > 0 {
                        println!(
                            "lux: snapshot (+{} ~{} -{}) — nothing lost",
                            st.added.len(),
                            st.changed.len(),
                            st.removed.len()
                        );
                    }
                }
                Err(e) => eprintln!("lux: snapshot error: {e}"),
            }
            last_state = now;
        }
    }
    println!("\nlux: watcher stopped — history preserved");
    Ok(())
}

/// cheap change fingerprint: path list + sizes + mtimes
fn fingerprint(root: &PathBuf) -> Vec<(String, u64, u64)> {
    let mut out = Vec::new();
    walk(root, PathBuf::new(), &mut out);
    out.sort();
    out
}

fn walk(root: &std::path::Path, rel: PathBuf, out: &mut Vec<(String, u64, u64)>) {
    let dir = root.join(&rel);
    let Ok(rd) = std::fs::read_dir(&dir) else { return };
    for e in rd.flatten() {
        let name = e.file_name();
        if rel.as_os_str().is_empty() && (name == ".rage" || name == ".lux") {
            continue;
        }
        let child = rel.join(&name);
        let Ok(meta) = e.metadata() else { continue };
        if meta.is_dir() {
            walk(root, child, out);
        } else if meta.is_file() {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            out.push((child.to_string_lossy().to_string(), meta.len(), mtime));
        }
    }
}

/// block until ctrl-c is pressed
pub fn wait_for_ctrlc() {
    install_ctrlc();
    while !STOP.load(Ordering::SeqCst) {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

fn install_ctrlc() {
    STOP.store(false, Ordering::SeqCst);
    #[cfg(windows)]
    unsafe {
        extern "system" fn handler(_ctrl: u32) -> u32 {
            STOP.store(true, Ordering::SeqCst);
            1 // TRUE — handled
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn SetConsoleCtrlHandler(
                handler: Option<extern "system" fn(u32) -> u32>,
                add: i32,
            ) -> i32;
        }
        SetConsoleCtrlHandler(Some(handler), 1);
    }
    #[cfg(not(windows))]
    {
        // SIGINT default terminates — fine for phase 1
    }
}
