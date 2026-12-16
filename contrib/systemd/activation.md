# Linux socket activation

Use the supplied `douane.socket` with a service named `douane.service`. The
service must run Douane with its usual working directory and configuration.
Set `ListenStream` to the same numeric address and port as `[server].listen`
or the `--listen` override. Douane accepts exactly one listening TCP socket.
An address like `127.0.0.1:8787` keeps the listener local. A bare port can
expose it on all interfaces.

## First activation

Install the socket unit in `/etc/systemd/system/` and run
`systemctl daemon-reload`. Check the configuration with `douane --check`
under the service's usual account and working directory. This check skips
the socket itself.

Schedule a short interruption for the first transfer. Let existing calls
finish and stop the standalone service to free the port. Then run

```sh
systemctl enable --now douane.socket
systemctl start douane.service
curl -fsS http://127.0.0.1:8787/health
```

Adjust the health URL if you changed the listener.

## Restarts and maintenance

Use `systemctl restart douane.service` for updates. Leave the socket running.
New connections can queue while the old process drains and the next one
loads accounts and refreshes models. The queue is finite and clients or
proxies can time out. The old process has up to `shutdown_grace_seconds` to
finish active requests. Allow additional time in `TimeoutStopSec` to save
state. Check proxy errors as well as health after a restart.

For maintenance run `systemctl stop douane.socket douane.service`. Stopping
only the service allows incoming traffic to start it again. To return to
service start the socket first, then the service.

Repeated startup failures can trip the start limit and close the listener.
Inspect `journalctl -u douane.service -u douane.socket`, correct the fault,
then run `systemctl reset-failed douane.service douane.socket` and start
both units again. Verify health through the proxy as well.
