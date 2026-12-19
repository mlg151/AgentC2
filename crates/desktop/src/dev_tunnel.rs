use std::{
    io,
    net::{Ipv4Addr, TcpListener},
    process::{Child, Stdio},
    thread,
    time::{Duration, Instant},
};

use agentc2_core::terminal::{ssh_binary, valid_ssh_target};
use tauri::Url;

use crate::terminal::Preview;

struct DevUrl<'a> {
    scheme: &'a str,
    target: &'static str,
    port: u16,
    suffix: &'a str,
}

impl<'a> DevUrl<'a> {
    fn parse(raw: &'a str) -> Result<Self, String> {
        let invalid =
            || "Only explicit loopback HTTP(S) development ports can be forwarded".to_owned();
        if raw.len() > 2048
            || raw
                .chars()
                .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '\\')
        {
            return Err(invalid());
        }
        let (scheme, rest) = raw.split_once("://").ok_or_else(invalid)?;
        let start = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (host, explicit_port) = rest[..start].rsplit_once(':').ok_or_else(invalid)?;
        let target = match host.to_ascii_lowercase().as_str() {
            "localhost" | "127.0.0.1" => "127.0.0.1",
            "[::1]" => "[::1]",
            _ => return Err(invalid()),
        };
        let port: u16 = explicit_port
            .parse()
            .ok()
            .filter(|port| *port > 0 && explicit_port.bytes().all(|byte| byte.is_ascii_digit()))
            .ok_or_else(invalid)?;
        let url = Url::parse(raw).map_err(|_| invalid())?;
        if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(invalid());
        }
        Ok(Self {
            scheme,
            target,
            port,
            suffix: &rest[start..],
        })
    }

    fn mapped(&self, port: u16) -> String {
        format!("{}://127.0.0.1:{port}{}", self.scheme, self.suffix)
    }
}

/// Child lifetime belongs to the attached terminal, never the renderer.
pub struct Forward {
    pub port: u16,
    pub destination: (&'static str, u16),
    child: Child,
}

impl Forward {
    pub fn alive(&mut self) -> bool {
        self.child.try_wait().is_ok_and(|exit| exit.is_none())
    }

    #[cfg(all(test, unix))]
    pub(super) fn for_test(child: Child) -> Self {
        Self {
            port: 0,
            destination: ("127.0.0.1", 8080),
            child,
        }
    }
}

impl Drop for Forward {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn forward_args(ssh: (&str, u16), local_port: u16, dev: &DevUrl<'_>) -> io::Result<Vec<String>> {
    if !valid_ssh_target(ssh.0, ssh.1) {
        return Err(io::Error::other("Invalid configured SSH route"));
    }
    let options = [
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=10",
        "-o",
        "StrictHostKeyChecking=yes",
        "-o",
        "ControlPath=none",
        "-o",
        "ExitOnForwardFailure=yes",
        "-o",
        "ServerAliveInterval=15",
        "-o",
        "ServerAliveCountMax=2",
        "-N",
        "-p",
    ];
    let mut args = options.map(str::to_owned).to_vec();
    args.extend([
        ssh.1.to_string(),
        "-L".into(),
        format!("127.0.0.1:{local_port}:{}:{}", dev.target, dev.port),
        "--".into(),
        ssh.0.to_owned(),
    ]);
    Ok(args)
}

fn open_forward(ssh: (&str, u16), dev: &DevUrl<'_>) -> io::Result<Forward> {
    let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?
        .local_addr()?
        .port();
    let mut forward = Forward {
        port,
        destination: (dev.target, dev.port),
        child: agentc2_core::host_process::command(ssh_binary())
            .args(forward_args(ssh, port, dev)?)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?,
    };
    // Probe only `/` on the local listener; never log the terminal URL's path or query.
    let url = format!("{}://127.0.0.1:{port}/", dev.scheme);
    let host = format!("Host: {}:{}", dev.target, dev.port);
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline && forward.alive() {
        let status = agentc2_core::host_process::command("curl")
            .args([
                "-q",
                "--noproxy",
                "*",
                "--max-time",
                "1",
                "--head",
                "--insecure",
                "--header",
                &host,
                "--",
                &url,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if status.success() && forward.alive() {
            return Ok(forward);
        }
        thread::sleep(Duration::from_millis(150));
    }
    Err(io::Error::other(
        "Remote development server is unavailable; retry from the attached terminal",
    ))
}

async fn resolve_dev_url(
    preview: &Preview,
    name: &str,
    attachment: &str,
    url: &str,
) -> Result<String, String> {
    let dev = DevUrl::parse(url)?;
    let _forward = preview.opening_forward.lock().await;
    let (_selection, current) = preview.tool_scope(false).await?;
    if name != current {
        return Err("Selected terminal changed; no forward was opened".into());
    }
    let attachment = preview
        .tool_attachment_for_upload(attachment)
        .map_err(|_| "Terminal attachment changed; no forward was opened".to_owned())?;
    let Some((target, ssh_port)) = preview.selected_chat_host() else {
        return Ok(url.to_owned());
    };
    if let Some(port) = preview.forward_port(name, &attachment, (dev.target, dev.port))? {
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
    fn tunnel_scope_is_loopback_with_an_explicit_port_and_preserves_suffix() {
        for raw in [
            "http://localhost/",
            "http://localhost:0/",
            "http://localhost:65536/",
            "http://user@localhost:80/",
            "http://localhost:80@host/",
            "https://127.1:80/",
            "http://example.com:80/",
            "http://localhost:80/\\evil",
            "ftp://localhost:80",
        ] {
            assert!(DevUrl::parse(raw).is_err(), "{raw}");
        }
        let url = DevUrl::parse("https://[::1]:443/dev?q=1#test").unwrap();
        assert_eq!(url.mapped(1234), "https://127.0.0.1:1234/dev?q=1#test");
        let args = forward_args(("disposable-test", 2222), 1234, &url).unwrap();
        assert!(args.contains(&"StrictHostKeyChecking=yes".into()));
        assert!(args.ends_with(&[
            "127.0.0.1:1234:[::1]:443".into(),
            "--".into(),
            "disposable-test".into()
        ]));
        assert!(forward_args(("-oProxyCommand=anything", 2222), 1234, &url).is_err());
    }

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
