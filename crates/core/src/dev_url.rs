use std::{
    io,
    net::{Ipv4Addr, TcpListener},
    process::{Child, Stdio},
    thread,
    time::{Duration, Instant},
};

use crate::terminal::{ssh_binary, valid_ssh_target};
use url::Url;

pub struct DevUrl<'a> {
    scheme: &'a str,
    target: &'static str,
    port: u16,
    suffix: &'a str,
}

impl<'a> DevUrl<'a> {
    pub fn parse(raw: &'a str) -> Result<Self, String> {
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

    pub fn mapped(&self, port: u16) -> String {
        format!("{}://127.0.0.1:{port}{}", self.scheme, self.suffix)
    }

    pub fn local(&self) -> String {
        format!(
            "{}://{}:{}{}",
            self.scheme, self.target, self.port, self.suffix
        )
    }

    pub fn scheme(&self) -> &str {
        self.scheme
    }

    pub fn destination(&self) -> (&'static str, u16) {
        (self.target, self.port)
    }
}

#[cfg(any(feature = "development-preview", test))]
pub(crate) fn observed_urls(text: &str) -> Vec<&str> {
    static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let pattern = PATTERN.get_or_init(|| {
        regex::Regex::new(r#"(?i)https?://[^\s<>"'`\\\x00-\x1f]+"#)
            .expect("fixed development URL pattern")
    });
    let mut urls = Vec::new();
    for value in pattern.find_iter(text) {
        let url = value.as_str().trim_end_matches([')', ',', '.', ';', ']']);
        if DevUrl::parse(url).is_ok() && !urls.contains(&url) {
            urls.push(url);
            if urls.len() == 8 {
                break;
            }
        }
    }
    urls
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

    pub fn from_child(port: u16, destination: (&'static str, u16), child: Child) -> Self {
        Self {
            port,
            destination,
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
    let (target, target_port) = dev.destination();
    args.extend([
        ssh.1.to_string(),
        "-L".into(),
        format!("127.0.0.1:{local_port}:{target}:{target_port}"),
        "--".into(),
        ssh.0.to_owned(),
    ]);
    Ok(args)
}

pub fn open_forward(ssh: (&str, u16), dev: &DevUrl<'_>) -> io::Result<Forward> {
    let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?
        .local_addr()?
        .port();
    let (target, target_port) = dev.destination();
    let child = crate::host_process::command(ssh_binary())
        .args(forward_args(ssh, port, dev)?)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let mut forward = Forward::from_child(port, (target, target_port), child);
    // Probe only `/` on the local listener; never log the terminal URL's path or query.
    let url = format!("{}://127.0.0.1:{port}/", dev.scheme());
    let host = format!("Host: {target}:{target_port}");
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline && forward.alive() {
        let status = crate::host_process::command("curl")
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_distinct_explicit_loopback_urls_in_output() {
        let output = "Invalid http://localhost:0 https://some-host:1234/ http://localhost:65536/\n\
                      Ready at (HTTP://LOCALHOST:4001/path?q=test#intro), or `https://[::1]:443/`.\n\
                      Restarted HTTP://LOCALHOST:4001/path?q=test#intro";
        assert_eq!(
            observed_urls(output),
            [
                "HTTP://LOCALHOST:4001/path?q=test#intro",
                "https://[::1]:443/",
            ]
        );
    }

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
}
