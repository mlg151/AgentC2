//! A second ordinary launch can only ask the existing desktop to present its
//! window. The workspace lock remains the sole authority to start a writer.
//! An empty directory beside the workspace carries no arguments or commands
//! and works across package formats without opening a network listener.
use std::{
    fs, io,
    path::Path,
    thread,
    time::{Duration, Instant},
};

use agentc2_core::workspace_store::WorkspaceStore;
use tauri::{Manager, Runtime};

pub(super) fn open(path: &Path, installed_launch: bool) -> io::Result<Option<WorkspaceStore>> {
    match WorkspaceStore::open(path) {
        Ok(store) => Ok(Some(store)),
        Err(error) if installed_launch && error.kind() == io::ErrorKind::WouldBlock => {
            let request = path.with_extension("reopen");
            match fs::create_dir(&request) {
                Ok(()) => {}
                // Simultaneous clicks share a single presentation.
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
            // Only the owner acknowledges. Older versions, preview sessions
            // and unresponsive desktops must still report the lock error.
            let deadline = Instant::now() + Duration::from_secs(3);
            while request.try_exists()? {
                if Instant::now() >= deadline {
                    return Err(error);
                }
                thread::sleep(Duration::from_millis(25));
            }
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

pub(super) fn present<R: Runtime>(app: &tauri::AppHandle<R>) -> tauri::Result<()> {
    let window = app
        .get_webview_window("main")
        .ok_or(tauri::Error::WindowNotFound)?;
    window.show()?;
    window.unminimize()?;
    window.set_focus()
}

fn handle_request(path: &Path, present: impl FnOnce() -> tauri::Result<()>) {
    let request = path.with_extension("reopen");
    if request.symlink_metadata().is_ok_and(|meta| meta.is_dir())
        && fs::read_dir(&request).is_ok_and(|mut entries| entries.next().is_none())
    {
        match present() {
            Ok(()) => {
                if let Err(error) = fs::remove_dir(request) {
                    eprintln!("Could not acknowledge desktop relaunch: {error}");
                }
            }
            Err(error) => eprintln!("Could not restore main window: {error}"),
        }
    }
}

pub(super) fn listen<R: Runtime>(
    app: tauri::AppHandle<R>,
    workspace: &Path,
    mut quit: tokio::sync::watch::Receiver<bool>,
) {
    let path = workspace.to_owned();
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::select! {
                _ = quit.changed() => break,
                _ = tokio::time::sleep(Duration::from_millis(400)) => {
                    handle_request(&path, || present(&app));
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unrelated_directory_cannot_continually_steal_focus() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.json");
        let unrelated = path.with_extension("reopen").join("other-data");
        fs::create_dir_all(&unrelated).unwrap();
        handle_request(&path, || panic!("unrelated directory activated desktop"));
        assert!(unrelated.is_dir());
    }

    #[test]
    fn an_unresponsive_owner_does_not_report_a_successful_relaunch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.json");
        let _owner = WorkspaceStore::open(&path).unwrap();
        assert_eq!(
            open(&path, true).err().unwrap().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn relaunch_reopens_the_owner_without_taking_its_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.json");
        let owner = open(&path, true).unwrap().unwrap();
        let original = fs::read(&path).unwrap();
        let other = dir.path().join("other/workspace.json");
        let _independent = open(&other, true).unwrap().unwrap();
        let second = thread::spawn({
            let path = path.clone();
            move || open(&path, true)
        });
        let mut presentations = 0;
        while !second.is_finished() {
            handle_request(&other, || panic!("wrong workspace activated"));
            handle_request(&path, || {
                presentations += 1;
                Ok(())
            });
            thread::sleep(Duration::from_millis(10));
        }
        assert!(second.join().unwrap().unwrap().is_none());
        assert_eq!(presentations, 1);
        assert!(owner.snapshot().is_ok());
        assert_eq!(fs::read(&path).unwrap(), original);
        assert!(open(&path, false).is_err());
        handle_request(&path, || panic!("explicit CLI launch activated desktop"));
        drop(owner);
        assert!(open(&path, true).unwrap().is_some());
    }
}
