use std::collections::HashSet;
use std::fs;
use std::future::poll_fn;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};

use notify::event::{CreateKind, RemoveKind};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

pub(crate) struct VaultWatcher {
    _watcher: RecommendedWatcher,
}

/// Coalesce filesystem notifications into a single pending wakeup.
#[derive(Default)]
pub(crate) struct VaultChanges(Mutex<PendingChange>);

#[derive(Default)]
struct PendingChange {
    ready: bool,
    waker: Option<Waker>,
}

impl VaultChanges {
    fn signal(&self) {
        let waker = {
            let mut pending = self.0.lock().unwrap();
            pending.ready = true;
            pending.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    pub(crate) async fn recv(&self) {
        poll_fn(|cx| {
            let mut pending = self.0.lock().unwrap();
            if std::mem::take(&mut pending.ready) {
                Poll::Ready(())
            } else {
                pending.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        })
        .await
    }

    pub(crate) fn take_pending(&self) -> bool {
        std::mem::take(&mut self.0.lock().unwrap().ready)
    }
}

impl VaultWatcher {
    pub(crate) fn new(root: &Path) -> notify::Result<(Self, Arc<VaultChanges>)> {
        let root = root.canonicalize()?;
        let mut directories = HashSet::new();
        collect_directories(&root, &mut directories);
        let changes = Arc::new(VaultChanges::default());
        let signal = changes.clone();
        let watch_root = root.clone();
        let mut watcher = notify::recommended_watcher(move |result: notify::Result<Event>| {
            let Ok(event) = result else {
                signal.signal();
                return;
            };
            if event.need_rescan() {
                directories.clear();
                collect_directories(&watch_root, &mut directories);
                signal.signal();
                return;
            }
            if matches!(event.kind, EventKind::Access(_)) {
                return;
            }
            let mut relevant = false;
            for path in event.paths {
                let Ok(relative) = path.strip_prefix(&watch_root) else { continue };
                if relative.components().any(|part| is_hidden(part.as_os_str())) {
                    continue;
                }
                if is_directory(&path) {
                    if directories.insert(path.clone()) {
                        collect_directories(&path, &mut directories);
                    }
                    relevant = true;
                } else if directories.remove(&path) {
                    // A rename or removal can arrive after metadata disappears.
                    directories.retain(|dir| !dir.starts_with(&path));
                    relevant = true;
                } else if matches!(
                    event.kind,
                    EventKind::Create(CreateKind::Folder) | EventKind::Remove(RemoveKind::Folder)
                ) || path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("txt")
                }) {
                    relevant = true;
                }
            }
            if relevant {
                signal.signal();
            }
        })?;
        watcher.watch(&root, RecursiveMode::Recursive)?;
        Ok((Self { _watcher: watcher }, changes))
    }
}

fn is_hidden(name: &std::ffi::OsStr) -> bool {
    name.to_string_lossy().starts_with('.')
}

fn is_directory(path: &Path) -> bool {
    let Ok(metadata) = fs::symlink_metadata(path) else { return false };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    metadata.is_dir()
}

fn collect_directories(root: &Path, directories: &mut HashSet<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if !is_hidden(&entry.file_name()) && is_directory(&path) {
            directories.insert(path.clone());
            collect_directories(&path, directories);
        }
    }
}
