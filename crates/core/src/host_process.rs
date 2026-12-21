use std::{ffi::OsStr, process::Command};

use portable_pty::CommandBuilder;

/// Start a tool installed on the host with the host's library and module paths.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    let command = Command::new(program);
    #[cfg(any(target_os = "linux", windows))]
    let mut command = command;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Piped inventory, history and control requests have no console in
        // the GUI process. Keep Windows from allocating one for each child.
        // Interactive attachments use a separate ConPTY via pty_command.
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    #[cfg(target_os = "linux")]
    for (key, value) in appimage_overrides() {
        match value {
            Some(value) => command.env(key, value),
            None => command.env_remove(key),
        };
    }
    command
}

pub(crate) fn pty_command(program: impl AsRef<OsStr>) -> CommandBuilder {
    let command = CommandBuilder::new(program);
    #[cfg(target_os = "linux")]
    let mut command = command;
    #[cfg(target_os = "linux")]
    for (key, value) in appimage_overrides() {
        match value {
            Some(value) => command.env(key, value),
            None => command.env_remove(key),
        }
    }
    command
}

#[cfg(all(test, windows))]
#[test]
fn background_tool_has_no_visible_console() {
    const PROBE: &str = "AGENTC2_TEST_CONSOLE_CHILD";
    if std::env::var_os(PROBE).is_some() {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetConsoleWindow() -> *mut std::ffi::c_void;
        }
        #[link(name = "user32")]
        unsafe extern "system" {
            fn IsWindowVisible(window: *mut std::ffi::c_void) -> i32;
        }
        // CREATE_NO_WINDOW can retain a code page and a message-only
        // window. Only a visible console would interrupt the user.
        // SAFETY: the handle comes directly from this process's console.
        let window = unsafe { GetConsoleWindow() };
        assert!(window.is_null() || unsafe { IsWindowVisible(window) } == 0);
        println!("background child verified");
        return;
    }
    let output = command(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "host_process::background_tool_has_no_visible_console",
            "--nocapture",
        ])
        .env(PROBE, "1")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("background child verified"));
}

#[cfg(target_os = "linux")]
fn appimage_overrides() -> Vec<(&'static str, Option<std::ffi::OsString>)> {
    use std::{env, path::Path};

    let Some(appdir) = env::var_os("APPDIR") else {
        return Vec::new();
    };
    let root = Path::new(&appdir);
    if env::var_os("APPIMAGE").is_none() || !root.is_absolute() || root.parent().is_none() {
        return Vec::new();
    }
    // AppRun inserts paths to its private runtime. Keep them available to the
    // webview process, but do not pass them to system Python, Git, SSH or tmux.
    let paths = [
        "PATH",
        "LD_LIBRARY_PATH",
        "PYTHONHOME",
        "PYTHONPATH",
        "PERLLIB",
        "PERL5LIB",
        "XDG_DATA_DIRS",
        "GI_TYPELIB_PATH",
        "GTK_PATH",
        "GTK_DATA_PREFIX",
        "GTK_EXE_PREFIX",
        "GIO_MODULE_DIR",
        "GDK_PIXBUF_MODULE_FILE",
        "GDK_PIXBUF_MODULEDIR",
    ];
    paths
        .into_iter()
        .filter_map(|key| {
            let value = env::var_os(key)?;
            host_path(root, &value, key != "PATH").map(|value| (key, value))
        })
        .chain([("APPDIR", None), ("APPIMAGE", None)])
        .collect()
}

#[cfg(target_os = "linux")]
fn host_path(
    root: &std::path::Path,
    value: &OsStr,
    discard_empty: bool,
) -> Option<Option<std::ffi::OsString>> {
    let entries = std::env::split_paths(value).collect::<Vec<_>>();
    if !entries.iter().any(|entry| entry.starts_with(root)) {
        return None;
    }
    let host = entries.into_iter().filter(|entry| {
        !(entry.starts_with(root) || discard_empty && entry.as_os_str().is_empty())
    });
    Some(
        std::env::join_paths(host)
            .ok()
            .filter(|value| !value.is_empty()),
    )
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn strips_only_paths_from_the_mounted_image() {
        let root = Path::new("/tmp/.mount_agentc2");
        assert_eq!(
            host_path(root, "/tmp/.mount_agentc2/usr/".as_ref(), true),
            Some(None)
        );
        assert_eq!(
            host_path(
                root,
                "/tmp/.mount_agentc2/usr/lib:/usr/local/lib:".as_ref(),
                true
            ),
            Some(Some("/usr/local/lib".into()))
        );
        assert_eq!(
            host_path(
                root,
                "/tmp/.mount_agentc2/usr/bin:/tmp/.mount_agentc2-extra/bin:/usr/bin".as_ref(),
                false
            ),
            Some(Some("/tmp/.mount_agentc2-extra/bin:/usr/bin".into()))
        );
        assert_eq!(host_path(root, "/home/user/venv".as_ref(), true), None);
    }
}
