use std::{io, process::Stdio};

pub use agentc2_core::dev_url::Forward;
use agentc2_core::dev_url::{DevUrl, open_forward};

use crate::terminal::Preview;

async fn resolve_dev_url(
    preview: &Preview,
    name: &str,
    attachment: &str,
    url: &str,
) -> Result<String, String> {
    let dev = DevUrl::parse(url)?;
    let preview = preview.for_dev_url(name, attachment)?;
    let _forward = preview.opening_forward.lock().await;
    let (_selection, current) = preview.tool_scope(false).await?;
    let preview = preview.for_attachment()?;
    if name != current {
        return Err("Selected terminal changed; no forward was opened".into());
    }
    let attachment = preview
        .tool_attachment_for_upload(attachment)
        .map_err(|_| "Terminal attachment changed; no forward was opened".to_owned())?;
    let Some((target, ssh_port)) = preview.selected_chat_host() else {
        return Ok(url.to_owned());
    };
    if let Some(port) = preview.forward_port(name, &attachment, dev.destination())? {
        return Ok(dev.mapped(port));
    }
    let source = url.to_owned();
    let forward = tauri::async_runtime::spawn_blocking(move || {
        let dev = DevUrl::parse(&source)?;
        open_forward((&target, ssh_port), &dev).map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| error.to_string())??;
    let mapped = dev.mapped(forward.port);
    preview.keep_forward(name, &attachment, forward)?;
    Ok(mapped)
}

fn browser_command(raw: &str) -> io::Result<(&'static str, Vec<String>)> {
    DevUrl::parse(raw).map_err(io::Error::other)?;
    if cfg!(windows) {
        Ok((
            "rundll32",
            vec!["url.dll,FileProtocolHandler".into(), raw.to_owned()],
        ))
    } else if cfg!(target_os = "macos") {
        Ok(("open", vec![raw.to_owned()]))
    } else {
        Ok(("xdg-open", vec![raw.to_owned()]))
    }
}

fn open_browser(raw: &str) -> io::Result<()> {
    let (program, args) = browser_command(raw)?;
    let status = agentc2_core::host_process::command(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other("The system browser could not be opened"))
    }
}

#[tauri::command]
pub async fn terminal_dev_url(
    preview: tauri::State<'_, Preview>,
    name: String,
    attachment: String,
    url: String,
) -> Result<String, String> {
    resolve_dev_url(preview.inner(), &name, &attachment, &url).await
}

#[tauri::command]
pub async fn terminal_open_dev_url(
    preview: tauri::State<'_, Preview>,
    name: String,
    attachment: String,
    url: String,
) -> Result<String, String> {
    let mapped = resolve_dev_url(preview.inner(), &name, &attachment, &url).await?;
    let source = mapped.clone();
    tauri::async_runtime::spawn_blocking(move || open_browser(&source))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
    Ok(mapped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_launch_uses_native_argv_and_rejects_non_loopback_urls() {
        let url = "http://127.0.0.1:1234/dev?q=1";
        let (program, args) = browser_command(url).unwrap();
        if cfg!(windows) {
            assert_eq!(
                args,
                vec!["url.dll,FileProtocolHandler".to_owned(), url.to_owned()]
            );
        } else {
            assert_eq!(args, vec![url.to_owned()]);
        }
        #[cfg(target_os = "linux")]
        assert_eq!(program, "xdg-open");
        #[cfg(target_os = "macos")]
        assert_eq!(program, "open");
        #[cfg(windows)]
        assert_eq!(program, "rundll32");
        assert!(browser_command("https://example.com/").is_err());
    }
}
