<p align="center"><img src="docs/logo.svg" width="160" alt="Delayed logo"></p>

# Delayed

Run one machine as an OpenCode server for another machine over iroh
(QUIC peer-to-peer, hole punching, no open ports). One binary, `delayed`,
works the same on Linux, macOS and Windows. You don't need a shell script.

## Install (both machines)

You need [Rust](https://rustup.rs). Then:

```sh
cargo install --path iroh-tunnel
```

This puts `delayed` (`delayed.exe` on Windows) on your PATH.

No Rust on the other machine? Build it once on a machine with the same OS and CPU,
then copy `iroh-tunnel/target/release/delayed` (or `delayed.exe`) over.

## One-time (host)

Open OpenCode on the host, `/connect`, pick **Claude Agent**, `/models`, choose
a model. It uses the `claude` login already on this machine. No API key moves.

## Start (host)

Pick a folder for the host's files (key, password, ticket), then:

```sh
delayed host
```

This starts OpenCode on `127.0.0.1:4096` and the tunnel, writes
`iroh-ticket.json` and prints the password and the exact commands for the
other side. Ctrl-C stops both.

Options: `--port 4096`, `--opencode <path-to-opencode>`, `--ticket-out <file>`.
The password comes from `DELAYED_SECRET` or `OPENCODE_PASSWORD` if either is set.
Otherwise it uses `.server-password`, which is created on first run.

## Connect (other machine)

Copy `iroh-ticket.json` into a folder there, then from that folder:

```sh
delayed connect --secret <password>
```

In a second terminal, point OpenCode at the tunnel:

```sh
# macOS / Linux
OPENCODE_PASSWORD=<password> opencode --server http://127.0.0.1:4096
```

```powershell
# Windows PowerShell
$env:OPENCODE_PASSWORD='<password>'; opencode --server http://127.0.0.1:4096
```

`--ticket` takes JSON, `@file` or a file path, and defaults to
`./iroh-ticket.json`. `--listen` changes the local port.

## Commands

| Command           | Runs on      | Does                                                   |
| ----------------- | ------------ | ------------------------------------------------------ |
| `delayed host`    | host         | Starts OpenCode and the tunnel together (the usual way) |
| `delayed connect` | other machine | Local port → host over iroh                            |
| `delayed serve`   | host         | Tunnel only, to a server you started yourself (`--target`) |

`delayed <command> --help` shows every flag and its default.

## How it works

`iroh-tunnel/` is a small Rust crate (iroh 1.7 with tokio):

| File              | What's in it                                          |
| ----------------- | ----------------------------------------------------- |
| `src/main.rs`     | Command-line parsing, picks the command               |
| `src/host.rs`     | `host`: password, starting OpenCode, Ctrl-C           |
| `src/serve.rs`    | `serve`: iroh → local TCP, checks the secret          |
| `src/connect.rs`  | `connect`: local TCP → iroh                           |
| `src/identity.rs` | Key files, tickets, secret token, iroh endpoint setup |

- `serve` (and `host`) accepts iroh connections and pipes each QUIC stream to
  the local OpenCode port.
- `connect` listens on `127.0.0.1:4096` and pipes each TCP connection to the
  peer over iroh.
- Both sides share a secret. Every stream starts with `sha256(secret)`, and a
  stream with the wrong secret is dropped before it reaches OpenCode.
- Each side keeps its own key file in the folder it runs from
  (`.iroh-secret`, `.iroh-secret-client`, readable only by you), so the
  endpoint ID stays the same across restarts. The ticket carries the current
  addresses, so send the new `iroh-ticket.json` each run.

The ticket is a capability (endpoint ID + relay + addresses), so treat it like
the password. Relay servers see endpoint IDs and traffic timing. Contents are
end-to-end encrypted.

## Don't get banned

- ✅ Your own machines, your own account, encrypted tunnel, loopback only.
  This is remote-controlling your own Claude Code.
- ❌ Don't share a subscription login/token with other people, expose a port to
  the public internet, or resell access.
- This machine's login is a **team plan** (Cloudproai). Keep it personal and
  check your org's policy before pointing coworkers at it.

## License

MIT. See [LICENSE](LICENSE).
