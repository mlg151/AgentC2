# Development server tunnels

When a remote unit prints an `http://` or `https://` URL with an explicit `localhost`, `127.0.0.1`, or `[::1]` port, AgentC2 shows a **Tunnel :port** action in that unit's toolbar. Select it to open the remote server in your desktop browser. The detected URL is only a hint; AgentC2 checks that the server responds before reporting the tunnel as ready. The mapped local URL keeps the original path, query, and fragment. Several units on the same SSH host can share one forward for the same loopback address and port.

Tunnel startup uses the configured SSH target and strict host-key verification. The local listener binds only to `127.0.0.1`; the remote destination is restricted to loopback. A failed server or SSH connection is shown as **Retry :port**. Active forwards retry after SSH loss and close when their last attached unit detaches or the app quits. To open detected servers without selecting each action, enable **Auto-forward detected localhost URLs** for that SSH host in Settings. This preference is off by default.

AgentC2 does not record URL paths or query strings in tunnel error logs.

## Preview from a paired phone

Open the session, attach to its terminal or connect to its structured chat, and select **Development previews**. The list uses loopback URLs seen in recent session output. Select a URL to open it in your browser. The link can be claimed once within 60 seconds. A preview lasts up to 15 minutes and ends when you close the session view, disconnect the companion, or revoke its pairing.

Publish the preview listener through its own private Tailscale Serve endpoint. This command uses the default companion port `43127` and an HTTPS origin.

```bash
tailscale serve --bg --https=8443 http://127.0.0.1:43129
```

For a companion configured with a private Tailscale IP and HTTP, use the corresponding TCP endpoint.

```bash
tailscale serve --bg --tcp=8443 tcp://127.0.0.1:43129
```

The local preview port is the companion port plus two, or minus two if the companion port is `65534` or `65535`. Use external port `9443` if the companion origin already uses `8443`. AgentC2 starts the loopback listener when a paired device opens its first preview. The proxy strips companion credentials and supports WebSockets for live reload.
