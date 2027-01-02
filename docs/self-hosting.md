# Self-hosting Roomler

Everything, on your own machine, with no licence key, no activation, no device
cap, no licence check and no telemetry; devices check `roomler.ai` for updates
([Agent updates](#agent-updates)). The self-hosted edition is the same code that
runs the hosted service — there is no crippled community build. See
[`LICENSING.md`](../LICENSING.md) for why that is a licence commitment rather
than a current-version promise.

We collect no telemetry from self-hosted deployments. That is deliberate: the
product asks you to run a privileged daemon that can see your screen, so an
install that quietly reported home would be indefensible.

---

## What you are about to run

One container serves the web app and the API behind nginx. Around it: MongoDB,
Redis, MinIO for file storage, and optionally coturn as a relay.

| Pillar | Works self-hosted |
|---|---|
| Remote desktop in a browser tab | yes — peer-to-peer, the server only signals |
| Overlay mesh, tunnels, SOCKS5, exit nodes, MagicDNS | yes |
| `roomler ssh` (no `sshd`, no open port) | yes |
| Chat, rooms, files, search | yes |
| Video conferencing (mediasoup SFU) | yes, with the media-port caveat below |
| Push notifications, email, OAuth, billing | needs your own keys — see *Optional integrations* |

### Choose a profile

The server is one binary composed from six modules, and the published image
comes in five **profiles** — the same server with only the pillars you run.
A smaller profile is not a crippled one: it is the same code with fewer doors,
and `GET /health` on any of them lists the modules it actually mounts.

| Profile | Image tag | What it runs | Needs alongside it | What it skips |
|---|---|---|---|---|
| `full` (default) | `<tag>` | everything | MongoDB, Redis, MinIO, coturn, the media port range | — |
| `collab` | `<tag>-collab` | chat, rooms, files, video calls | MongoDB, Redis, MinIO, coturn, the media port range | the device fleet, the overlay mesh, tunnels, remote desktop |
| `remote` | `<tag>-remote` | devices + remote desktop | MongoDB, Redis, coturn | the SFU worker build, MinIO, the overlay mesh |
| `mesh` | `<tag>-mesh` | devices + overlay mesh, tunnels, `roomler ssh` | MongoDB, Redis, coturn (and DERP relays if you run them) | the SFU worker build, MinIO |
| `access` | `<tag>-access` | devices + remote desktop + mesh — no chat, no calls | MongoDB, Redis, coturn | the SFU worker build, MinIO |

Pick one by **tag** when you pull (`ROOMLER_IMAGE=ghcr.io/roomler/roomler-ai:<tag>-mesh`
in `.env.selfhost`, with the `<tag>` that `docker-compose.selfhost.yml` names) or by
**`ROOMLER_PROFILE`** when you build from source. No published
`v*` image carries the hosted service's billing and newsletter module — that is what `roomler.ai`
runs, not what you run.

> The same package also holds the **`hosted-<date>-<sha7>`** tags and the moving `hosted`
> pointer: the image `roomler.ai` itself deploys, built from every merge to `master` by the
> `hosted image` workflow (FR-73). It is the `full` composition **plus** the billing module,
> holds no secret (everything is configuration), and is public because the source is — but it
> is not a release: it is whatever `master` was an hour ago, with the Stripe webhook and the
> newsletter routes mounted. Pull a `v*` tag; leave `hosted-*` to the hosted service.

> A profile does not reject configuration it does not use: a `mesh` image given MinIO
> credentials simply never opens them. A web app built for `full` works against every
> profile — the navigation follows `GET /api/capabilities`, so a `mesh` server shows no
> chat or call surfaces even though the bundle carries them. Building your own bundle
> with `VITE_MODULES=fleet,network bun run build` prunes those routes out of it; the
> published image never needs that, the runtime answer alone decides.

---

## Quickstart

**You need** Docker with Compose v2, ~4 GB RAM, and ~10 GB disk.

```bash
git clone https://github.com/roomler/roomler-ai.git
cd roomler-ai

cp .env.selfhost.example .env.selfhost
```

Open `.env.selfhost` and fill in the four required values. Generate the two
secrets:

```bash
openssl rand -hex 32   # → ROOMLER_JWT_SECRET
openssl rand -hex 32   # → ROOMLER_TURN_SECRET
openssl rand -hex 24   # → MONGO_ROOT_PASSWORD
openssl rand -hex 24   # → MINIO_ROOT_PASSWORD
```

⚠️ Keep the datastore passwords alphanumeric. The Mongo one is interpolated into
a connection URL, so `@`, `:`, `/`, `?` or `#` inside it breaks the URL — and the
resulting failure looks like a wrong password rather than a quoting problem.

Then bring it up:

```bash
docker compose -f docker-compose.selfhost.yml --env-file .env.selfhost pull
docker compose -f docker-compose.selfhost.yml --env-file .env.selfhost up -d
```

⚠️ **Run `pull` first.** `up -d` on its own will *build* rather than fetch —
Compose treats a service with a `build:` section as buildable, so a missing
image is compiled from source instead of downloaded. Skipping the `pull` costs
you the twenty minutes the published image exists to save, and it does it
silently.

If `up -d` says `failed to bind host port … address already in use`, a connection of the
host may be sitting on one of the ports:
[ports a connection of the host can take](#ports-a-connection-of-the-host-can-take).

> Images are published at
> [`ghcr.io/roomler/roomler-ai`](https://github.com/orgs/roomler/packages/container/package/roomler-ai)
> for **linux/amd64 and linux/arm64**. The tag is a manifest list, so a
> Raspberry Pi, an Apple Silicon Mac and an x86 VPS all pull the same name and
> get the right image. Each architecture is built on its own native runner and
> smoke-tested there before publication — neither is emulated. The documented path
> itself runs on both as well: the `Self-host pull` lane pulls anonymously into an
> empty cache, runs `up -d`, and makes a two-party call directly and over the relay
> (`scripts/selfhost-pull-check.sh`, on every pull request that changes a compose
> file, and weekly).
>
> A `v*` tag older than `v0.4.247` is only in the old package,
> `ghcr.io/gjovanov/roomler-ai`: GHCR keeps a package with its owner, and the
> repository moved to the `roomler` organisation on 2026-12-08. To pin one, or roll
> back to one, name that package in `ROOMLER_IMAGE`.

### Or build it from source

Always available, and never merely a fallback: the server is AGPL-3.0, and a
published image must never be the only way to run it.

```bash
docker compose -f docker-compose.selfhost.yml --env-file .env.selfhost up -d --build
```

> **The build compiles the Rust server and mediasoup from source.** Measured
> **6 minutes** on a 2024 laptop (16 cores, Docker Desktop + WSL2); budget
> 15–20 on a small VPS or 2–4 cores. Subsequent starts are seconds.

> **Countries in the analytics.** The published image carries DB-IP's
> *IP to Country Lite* database ([CC BY 4.0](https://creativecommons.org/licenses/by/4.0/),
> credited on the dashboard) for the platform analytics' Countries breakdown. A
> source build carries it only if you run `scripts/fetch-geoip.sh` before
> building. Without it every country reads `unknown`, which is a supported
> state, and the boot log warns once. To turn country lookups off in either
> case, set `ROOMLER__STATS__GEOIP_MMDB` to an empty value. Details:
> [`files/geoip/README.md`](../files/geoip/README.md).

Watch it come up:

```bash
docker compose -f docker-compose.selfhost.yml --env-file .env.selfhost logs -f roomler
curl -fsS http://localhost:8080/health && echo OK
```

The server's log is plain text here: it colours its lines only when its output is a terminal,
and a container's output is not.

Open <http://localhost:8080> and register, then create your organization from
the dashboard. The organization owns your devices, invitations and rooms, and
you are its owner — there is no separate admin bootstrap step and no seeded
account.

⚠️ Registration through the web app creates the account only; the organization
is the next step, not part of the same form.

---

## Add your first machine

> ⚠️ **Do the TLS step below first if the machine is not this one.** Enrollment
> tokens must travel over TLS, so the agent **rewrites `http://` to `https://`**
> for any address that is not loopback (`crates/agent-core/src/enrollment.rs`).
> Against a plain-HTTP server that produces
> `SSL routines:ssl3_get_record:wrong version number` — an error that names
> neither the cause nor the fix. `http://localhost:8080` is exempt and works, so
> enrolling *this* machine needs nothing extra; every other machine needs
> [a real hostname with TLS](#putting-it-behind-a-real-hostname).
> Editing the address in a device's `config.toml` back to `http://` does not get
> around this. Every load of the config reads a remote `http://` as `https://`
> (FR-101 P1b, [security-baseline.md](security-baseline.md) §4). A lab that
> knowingly runs without TLS sets `allow_plaintext_server = true` in that
> device's config, which is the device owner's decision and never the server's.

Mint an enrollment token in the web app (**Devices → Enroll device**), then on
the machine you want to reach:

```bash
# Linux / macOS
curl -fsSL https://<your-host>/api/setup/install.sh | sh -s -- \
    --role daemon --token <enrollment-jwt>

# Windows (PowerShell, elevated)
& ([scriptblock]::Create((irm https://<your-host>/api/setup/install.ps1))) `
    -Role daemon-system -Token <enrollment-jwt>
```

The script you fetch **already points at your server**: the route that serves it
substitutes your `ROOMLER_PUBLIC_URL` for the built-in default before the bytes
leave the process, because a piped script has no way to see the URL it came from
(FR-50). You can still pass `--server` / `-Server` to override it.

⚠️ **This depends on `ROOMLER_PUBLIC_URL` being right.** If it is not a plain
`scheme://host[:port]`, the server logs a warning and serves the script with the
hosted default untouched — at which point the agent downloads from you and then
tries to enroll against `roomler.ai` with a token only your server can verify,
failing with an authentication error that says nothing about the real cause.
Pass `--server` explicitly if you see that warning. The same value drives your
OAuth returns, invite links and CORS policy, so it is worth getting right
regardless.

⚠️ **On Windows, `irm … | iex` cannot pass arguments at all** — no `-Server`,
no `-Token`. The `scriptblock` form above is the one that can, and it is what
`scripts/install.ps1`'s own header documents.

The token is single-use and expires in 10 minutes. The agent connects
**outbound only** — nothing needs to be opened on the machine you are enrolling.

Then, from the web app, open its desktop; or from any enrolled machine:

```bash
roomler ping   <name>          # every node has a stable IP and a MagicDNS name
roomler ssh    <name>          # a shell, with no sshd and no listening port
roomler forward --agent <name> --local 127.0.0.1:5432 --remote db.internal:5432
```

---

## Putting it behind a real hostname

Optional while you are trying it out on one machine, **required the moment you
add a second** — enrollment refuses plaintext to anything but loopback, as the
warning above explains.

Terminate TLS in front of the stack and point it at `ROOMLER_HTTP_PORT`. The app
needs WebSocket upgrades on `/ws` and `/derp`, and both are long-lived — set
generous read timeouts or sessions will be cut every 60 seconds.

⚠️ Whatever you put in front must **forward `Upgrade` and `Connection`**. A
proxy that drops them leaves a device that enrolls successfully and is then
never seen online again, because the agent's control socket can never open —
and nothing in the UI distinguishes that from a machine that is switched off.

```caddy
roomler.example.com {
    reverse_proxy 127.0.0.1:8080
}
```

Caddy handles WebSockets and certificates with no further configuration. With
nginx, add the usual `Upgrade` / `Connection` headers and
`proxy_read_timeout 3600s`.

Then update `.env.selfhost` and restart:

```bash
ROOMLER_PUBLIC_URL=https://roomler.example.com
ROOMLER_ANNOUNCED_IP=<the host's public IP>
ROOMLER_PUBLIC_IP=<the host's public IP>
ROOMLER_TURN_URL=turn:roomler.example.com:3478
```

⚠️ `ROOMLER_PUBLIC_URL` is used for OAuth callbacks and for the links inside
invitation and notification email. A stale value produces invitations that lead
nowhere, and it is not obvious from the failure.

---

## Conference media — the one part that is not a proxy problem

Remote desktop, tunnels, SSH and the overlay mesh are peer-to-peer with a relay
fallback, and work through anything. **Conference video is different**: browsers
send RTP straight at an address the server advertises, on a UDP port range, and
no reverse proxy is involved.

Two settings decide whether it works:

- `ROOMLER_ANNOUNCED_IP` — the address browsers send to. `127.0.0.1` works only
  for calls made on the host itself.
- `ROOMLER_MEDIA_MAX_PORT` — the last media port; the first is 40000. It decides how many
  people can be in calls at once: 16 with the default, 40031. See
  [more people in calls](#more-people-in-calls).

⚠️ Don't give the `roomler` service `network_mode: host` with this compose file.
The compose service names stop resolving on the host network, so the server loops
on `Server selection timeout … Address: mongo:27017` and the web port answers 502.

If signalling looks perfect and no video arrives, this is nearly always the
cause. `connect_transport` succeeding proves only that the client sent its DTLS
parameters — it says nothing about whether packets can flow.

### More people in calls

Each participant of a call takes 2 media ports, one to send and one to receive, each over UDP and
over TCP. The default range, 40000 to 40031, therefore holds **16 participants at once, in all
calls together**. The 17th gets no media: the page stays at "Ready to join?", and the
server logs `no more available ports`.

One line in `.env.selfhost` raises it:

```bash
ROOMLER_MEDIA_MAX_PORT=40127   # 128 ports, 64 participants
```

1. Take the number from the table below: the last port is 39999 + 2 × the participants you want at once.
2. Open the same range in the firewall in front of the host, UDP **and** TCP. TCP serves people
   whose network blocks UDP.
3. If you reserved the ports, [widen that line too](#ports-a-connection-of-the-host-can-take).
4. Run `up -d`. It replaces the server's container, so calls in progress end.

What a range costs, measured on a machine with 4 vCPUs and 16 GiB, Docker 28.0.4 and Compose
2.38.2, with Docker's default settings. The time of a server restart is also what a crash costs:

| `ROOMLER_MEDIA_MAX_PORT` | Participants at once | Memory more than the default | `up -d` | Server restart to `/health` | Docker restart to `/health` |
|---|---|---|---|---|---|
| 40031, the default | 16 | | 20 s | 16 s | 18 s |
| 40063 | 32 | 0.3 GiB | 23 s | 21 s | 22 s |
| **40127** | **64** | 0.6 GiB | 30 s | 34 s | 35 s |
| 40255 | 128 | 1.4 GiB | 46 s | 68 s | 107 s |
| 40511 | 256 | 3.0 GiB | 87 s | 160 s | 235 s |

The memory is Docker's own: it runs two processes for each published port. With
`{ "userland-proxy": false }` in `/etc/docker/daemon.json` it runs none, and every size measured
took the same memory. That is a setting of the whole engine, for every container on the host, and it
leaves the restart time as it is: 32 s for 40127, 66 s for 40255 and 163 s for 40511.

**The limit.** `40127` is the size we suggest and `40255` is the largest we support, 128 participants on
one server. Beyond it a crash or a restart takes minutes, because Docker sets up each port one by
one. More than that needs a change in the server, not in this file.

Measured with `40127`: 64 participants of one call each got answers on all their ports, over UDP
and over TCP, and the 65th was refused, three times in three. With 16 of them in one call, two real
browsers in another call saw each other in three of three; with the default range they could not join in three of
three. The 64 were small test clients that hold their ports and send no video.

The ports are not the only limit. A call's work is on the CPU: every camera is sent on to every
other participant, and one meeting runs on one media worker, so on one core
(`ROOMLER_MEDIASOUP_WORKERS` spreads several meetings, not one). How many cameras one core carries
was not measured here. The [relay's own ports](#sizing-the-range) are a separate range and stay as they are.

**Why not `network_mode: host`?** It needs no mapped port, and it takes away what the mapping
gives. Everything in the container would listen on the host's own addresses, the API's own port
behind nginx included. The relay may send to its own address, and that would be the host's, so
anyone with an account could reach the host's UDP services through it. And the server could not
find its datastores by name: they would have to be published on the host too. This file does not
support it.

### Ports a connection of the host can take

The media ports, 40000 to 40031 by default, and the relay's, 49152 to 49252, lie in the range Linux
gives outgoing connections a port from (32768 to 60999 by default). So any connection of the
host can sit on one of them when `up -d` wants it, and then the server does not start:

```text
failed to bind host port 0.0.0.0:40020/tcp: address already in use
```

`sudo ss -tuanp 'sport = :40020'` names what holds the port. Tell Linux to keep the ports out
of that range, on the Linux host itself:

```bash
cat /proc/sys/net/ipv4/ip_local_reserved_ports   # empty, unless something here reserves ports already
echo 'net.ipv4.ip_local_reserved_ports = 40000-40031,49152-49252' | sudo tee /etc/sysctl.d/90-roomler.conf
sudo sysctl -p /etc/sysctl.d/90-roomler.conf
```

It holds from then on, and the file brings it back after a reboot. A program that asks for one
of these ports by number, as Docker does, still gets it; nothing else on the host changes. The
line replaces the whole list, so if the first command printed ports, add them to it. A
connection that already has one of the ports keeps it until it ends. Then run
`up -d --force-recreate roomler`: after a failed start, Docker 29 starts the same container without a
network, so a plain `up -d` reports success and the server never answers (3 of 3 on 29.1.3 and on 29.4.2, never on 28.0.4).
If you widen a range, change it here too.

To take it back, delete the file and run `sudo sysctl -w net.ipv4.ip_local_reserved_ports=`,
with what the first command printed after the `=`, or with nothing.

---

## The TURN relay

coturn carries traffic for peers that have no direct path, and for a browser told
to use nothing else. It is optional: the DERP floor over the API's own port keeps
tunnels, SSH and the overlay connected without it. A browser cannot use that floor
([what you give up](#running-without-the-relay)). A broken coturn goes unnoticed easily. `/health` stays 200, the server keeps
advertising the TURN URLs, and the only sign is in a client's log:
`TURN allocate failed … no answer to any try` when nothing answers on 3478
(`attribute not found` from a daemon older than #2781).

### How to tell that it is healthy

Run this on the host:

```bash
bash scripts/selfhost-coturn-check.sh
```

It starts the stack's server, with coturn in it, if it is not running, watches coturn for 30 seconds, then drives the
image's own TURN client through the published port, with credentials minted the way
the server mints them. It exits non-zero and names what failed. Each run leaves 9 relay
ports held for up to 13 minutes, because the client does not end what it allocates over UDP.
Measured once on a fresh install of this file with coturn 4.18.0: the run left 9, and the last
of them came free 12 min 53 s after it ended.

| It says | What is wrong |
|---|---|
| `coturn is not staying up` | A crash loop. See below. |
| `coturn does not run as nobody …` | An edited file starts it another way, so a fault in coturn could reach the server beside it. See [what coturn can reach](#why-coturn-runs-inside-the-servers-container). |
| `no relay allocation` | Nothing answers on 3478. Check the `roomler` service's ports, and that it is running. |
| `coturn has no free relay port` | Under any line. Allocations hold all 101 ports, so no client can get a relay until one ends, and coturn logs `create_relay_ioa_sockets: no available ports` as it refuses them. A relayed Chrome participant holds up to 4 for each network, and a Firefox one 6, relayed or not, so about 16 to 25 participants at once fill them. A client that vanished can keep its ports for up to an hour. See [sizing the range](#sizing-the-range) and [when the range is full](#when-the-range-is-full). |
| `coturn hands out … but its --external-ip is …` | The relay address is not the public address. Clients would be told the wrong place. |
| `CreatePermission to the public address … is refused` | No call can use this relay: every browser asks for this first. coturn logs `A peer IP … denied in the range`, because it rewrites the public address to its own before the deny list reads it. An edited file has lost `--allowed-peer-ip`. |
| `relay to relay carried nothing` | Two relayed clients cannot reach each other. |
| `a listener in the server's container got nothing back` | An edited file runs coturn away from the server. A relay to the public address lands on coturn's own address, so a call signals and carries no media. |
| `NOT refused` | The deny list has a hole. See [what it refuses](#what-the-relay-refuses). |
| `could not ask about` | coturn gave no answer about that peer, so this proves nothing about the deny list. The lines under it say why. |
| `NOTE the relay address is 127.0.0.1` | Not a failure, but only this machine can use it. See [the two addresses](#the-two-addresses-to-set). |
| `NOTE roomler was not running, so this started it` | The server had stopped, coturn with it, and the note says why. |

### Running without the relay

Put this in `.env.selfhost` and run `up -d`:

```bash
ROOMLER_RELAY=off
```

The server then starts no coturn and hands out no relay address. Take the line out and run `up -d`
again, and the relay is back.

- **What you give up.** Tunnels, SSH and the overlay fall back to the DERP floor when they find no
  direct path. A browser has no such floor. Remote desktop then needs a direct path, or a browser on a
  machine that is itself enrolled, and a person whose network lets nothing reach the
  [media ports](#conference-media--the-one-part-that-is-not-a-proxy-problem) gets no sound
  or picture in a call. The overlay also asks coturn which public address a device has, so two devices
  behind different routers meet directly less often.
- **What stays.** The coturn image is still pulled, and its service reads `Exited (0)`. The relay's
  ports stay published with nothing behind them. If that matters, delete these three lines under
  `roomler`'s `ports:`: `3478:3478/udp`, `3478:3478/tcp` and `49152-49252:49152-49252/udp`.
- **Only `off` turns it off.** Any other value leaves the relay on, and the server's log says so in
  one line.
- **`off` means no relay at all**, so don't use it with a relay of your own elsewhere: it takes
  `ROOMLER_TURN_URL` away too. For that, leave it out and set `ROOMLER_TURN_URL` to your relay. The
  server signs its credentials with `ROOMLER_TURN_SECRET`, so that relay needs the same secret, as
  coturn's `static-auth-secret`. This was read in the code and not tried.

### What a crash loop looks like

coturn runs inside the `roomler` container, so `docker compose ps` does not show its state. Its
lines are in the server's log, each marked `coturn |`:

```bash
docker compose -f docker-compose.selfhost.yml --env-file .env.selfhost logs --no-log-prefix roomler | grep -a '^coturn |' | grep -aE 'coturn ended with|unrecognized option'
```

`coturn ended with exit …, and starts again in 5 s` once is a coturn that came back. The same line
every few seconds is a loop, and the reason stands above it. The server runs on either way.

The `coturn` service in the list is not the relay. It lays coturn's files down for the server and
ends, so `Exited (0)` is right for it.

⚠️ `logs --tail` hides it: coturn prints its full help text after the line that says
why it quit.

### What is pinned

`coturn/coturn:4.18.0-r0`, by its multi-arch digest, in both compose files. `latest`
moved to 4.18.0, which removed `--no-dtls`, a flag this file passed, and every fresh
install crash-looped from then on. Nothing replaces that flag: with no certificate
configured, coturn opens no TLS or DTLS listener at all.

To move the pin, change the line in both files and run the check. The
`selfhost-coturn` lane runs it on any PR that changes either file.

### Why coturn runs inside the server's container

A browser asks the relay for the SFU at the public address, and coturn rewrites that
address to its own before it sends. So the SFU has to listen on coturn's own address, and the
two have to share a network.

Until #3383 coturn was a container of its own that joined the server's network. Docker ties such
a container to one start of the other: when the server was down at the moment Docker started
coturn, coturn stayed `exited`, and Docker did not try again. `/health` still answered 200, so
nothing said that the relay was gone. Now coturn is a second process in the server's container:

- **Whatever brings the server back brings the relay back**, because there is no second container
  to lose.
- **The server never depends on the relay.** The container ends when the server does. When coturn
  ends, a loop starts it again after 5 s, and the server runs on.
- **coturn's bytes are still the pinned image's.** The `coturn` service copies the program and its
  libraries out of that image into the `coturn_data` volume, and the server's container
  mounts them read-only. A moved pin replaces the server's container too.
- **coturn still sees only its own files.** It runs as `nobody`, with no capability and an empty
  environment, in a root directory that holds nothing but the copied files. It cannot read the
  server's files, its environment or its secrets. It does share the container's process list and
  its memory and CPU, which a container of its own did not. The check reads the user, the
  capabilities and the root directory at every run.

### If the server's process dies

Docker brings the container back, and the relay with it. There is nothing to do. The relayed
calls of that moment end, as they do for every call when the server dies.

Measured on Compose 2.38.2 with Docker 28.0.4 and 29.1.3, on the file before #3383 and on this one.
After each fault nobody touched the stack, and "back" means that two relayed clients and a
listener beside the SFU each got packets through the relay within 90 s of `/health`:

| Fault | Relay back, before | Relay back, now |
|---|---|---|
| the server is killed once | 6 of 6 | 6 of 6 |
| the server is killed 10 times in a row, each time as soon as it answers | **0 of 6** | 6 of 6 |
| `docker restart`, and Compose's `restart roomler` | 12 of 12 | 12 of 12 |
| `docker stop`, 20 s, `docker start` | **0 of 6** | 6 of 6 |
| `up -d --force-recreate roomler` | **0 of 6** | 6 of 6 |
| Docker is restarted | **23 of 24** | 24 of 24 |
| Docker is restarted and Mongo is held back for 75 s | 6 of 6 | 6 of 6 |
| coturn alone is killed | not run | 6 of 6, and the server was not restarted |

Mongo held back means that the engine started without it for 75 s, as after a reboot with a slow
disk. The server ends about every 30 s until Mongo answers, and Docker starts it again each time.

### If the server is replaced

A new image or a changed setting replaces the server's container, and coturn starts in the new
one. `up -d` for the whole file, `up -d roomler` and `up -d --force-recreate roomler` all do.

### The two addresses to set

`ROOMLER_PUBLIC_IP` is what coturn tells clients its relay address is.
`ROOMLER_TURN_URL` is where the server tells them to find coturn. Both default to
`127.0.0.1`, and that fails silently for anyone on another machine. With the URL left
alone, a client looks for the relay at its own loopback. With only the IP left alone,
coturn starts clean and logs no error, and a client that reaches it gets an allocation
and can send through it, but the address that client gives its peer is `127.0.0.1`,
which is the peer's own loopback. Set both to an address clients can reach, as in
[Putting it behind a real hostname](#putting-it-behind-a-real-hostname).

A LAN address works for `ROOMLER_PUBLIC_IP`, although the deny list covers it, because
coturn rewrites it to its own before the check.

⚠️ The server hands out more TURN URLs than this coturn serves, and this file opens only
3478, over UDP and TCP, with no TLS. A call's browsers get four
(`VariantCaps::media`, `crates/remote_control/src/turn_url.rs:68`): `turn:…:3478`,
`turn:…:443?transport=udp`, `turn:…:3478?transport=tcp` and
`turns:…:5349?transport=tcp`. Remote control, the overlay and tunnels get six
(`VariantCaps::default`, `turn_url.rs:53`): the same, plus `turns:` on 443 over UDP and
over TCP. A failed allocation that names port 443 or 5349 is expected here and costs a
client time, not the relay: nothing answers there, so nothing is allocated and no
[relay port](#relay-ports) is held.

### What the relay refuses

Anyone with an account on your server can get a TURN credential, so the relay must not
be a way into the machines around it. With the shipped flags it answers 403 to a peer in:

| Range | Refused by |
|---|---|
| `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16` | the `--denied-peer-ip` lines |
| `100.64.0.0/10`, the range overlay meshes use | the `--denied-peer-ip` lines |
| `169.254.0.0/16`, including the cloud metadata address | coturn 4.18.0 itself |
| loopback, `0.0.0.0`, `255.255.255.255` | coturn itself |
| multicast | `--no-multicast-peers` |

It has no IPv6 relay: a client that asks for one gets 440, so no IPv6 peer is reachable
through it either.

That includes the other containers on the stack's network and its gateway, which
reaches every listener on the host. The check tries each of them.

**One address passes:** the server container's own, through `--allowed-peer-ip`. coturn
needs it to reach the SFU. On it, a relay can reach only UDP ports that are already
published to the world: coturn's, its relay ports and the SFU's.
`--no-tcp-relay` answers a TCP relay allocation with 442, so the TCP listeners on that
address, the API among them, stay out of reach. Clients still reach coturn over TCP:
browsers and the agent only ever ask for a UDP relay.

The relay still carries UDP to public addresses. That is what a TURN relay does.

### Relay ports

The file gives coturn 101 ports, 49152 to 49252. Each allocation holds one until its client
ends it or its lifetime runs out, and a client that vanishes leaves it to run out. With
all 101 held, coturn answers 508 to the next allocation, and that client gets no relay:
see [when the range is full](#when-the-range-is-full).

A browser in a call opens two peer connections, one that sends and one that receives, and
each asks the relay for one allocation for every TURN URL that answers. On this file two
answer: 3478 over UDP and 3478 over TCP. Media rides a UDP allocation, and the TCP one is
held unused.

A port forward on `webrtc-dc-v1` holds two for as long as its session lives, one at each end and
over UDP alone, also where its direct path works
([tunnels.md](tunnels.md#an-exit-gathers-with-its-sessions-ice-servers-5578)).

Every number from here to the end of this chapter was measured in November 2026 on a fresh
install of this file, done as the [Quickstart](#quickstart) says, on a Linux VM: Ubuntu
24.04, 4 vCPUs, 4 GiB, Docker 29.1.3, Compose 2.40.3 and coturn 4.18.0. The browsers ran on a
second Linux VM on the same LAN, about 0.2 ms away, on one network unless a row says
otherwise: Chromium 151 and Firefox 153, headless, as Playwright 1.62 ships them, so Chrome
here means Chromium 151. The relay was forced, with `ROOMLER__TURN__FORCE_RELAY: "true"` in
the `roomler` service's environment, unless a row says otherwise. The ports held were counted
on the server every 2 s, from coturn's own relay sockets. What one participant held:

| Participant | Relayed | On a direct path that works |
|---|---|---|
| Chrome 151 | up to 4 for each network that reaches the server while the call sets up, then 2 to 4 for each from about 45 s in | none |
| Firefox 153 | 6 | 6 |

| Call | Relay | Relay ports held: while it set up, then from about 45 s in |
|---|---|---|
| 2 × Chrome | forced | 8, then 7 |
| 2 × Chrome, over a 40 ms round trip | forced | 8, then 6 |
| 2 × Chrome, each with a second network | forced | 12, then 9 and 10, in two calls |
| 3 × Chrome | forced | 12, then 7 and 10, in two calls |
| 2 × Firefox | forced | 12 throughout, in three calls, one with a second network |
| 2 × Firefox | not forced | 12 throughout, in two calls |
| 2 × Chrome and 1 × Firefox | forced | 14, until two of them left 30 s in |
| 2 × Chrome and 2 × Firefox | forced | 20 throughout |
| 4 × Firefox | forced | 24, until they left 30 s in |
| 2 × Chrome, on the LAN and over a 40 ms round trip | not forced | 0, in two calls |

Hanging up gives them all back within 3 s. The counts differ for three reasons:

- **Chrome stops asking once its first path connects.** An allocation still on its way at
  that moment is one it no longer wants, and it is freed about 45 s into the call. That is
  most often a TCP one, so a Chrome participant settles at 2 to 4 for each network. When its
  direct path works, that path connects first and Chrome holds no allocation at all: over a
  LAN and over a 40 ms round trip alike.
- **Firefox asks for everything at once and keeps it**, relayed or not: 6 for the whole
  call, two more than its two connections account for, and it reports only 4 of them.
- **Chrome allocates from every network that reaches the server.** A second one adds its
  UDP allocations again: measured with a second interface, and with Docker's bridge on a
  Linux machine that runs a container, whose traffic leaves through the first network.
  Firefox did not use the second interface in the same test.

Safari was not measured: there was no macOS machine in the test.

### Sizing the range

Add up what the calls in progress hold, and what clients that vanished still hold
([below](#what-a-vanished-client-leaves-behind)). A term of "2 to 4" gives the sum a low end
and a high end. Size the range for the high end: that is what a Chrome participant holds
while its call sets up.

```
relay ports =  2 to 4 × relayed Chrome participants × their networks
            +       6 × Firefox participants, relayed or not
            +       2 × Chrome participants who closed the tab or the browser, or whose
                        browser died, in the last 10 minutes × their networks
            +  2 to 4 × Chrome participants whose machine dropped off the network
                        in the last 10 minutes × their networks
            +       3 × Firefox participants whose browser died in the last hour
            +       6 × Firefox participants whose machine dropped off the network
                        in the last hour
            +       9 × runs of the check in the last 13 minutes
```

It was checked against calls it was not drawn from, with its prediction written down before
each call. For three relayed Chrome participants it gives up to 12 while the call sets up,
then 6 to 12: the call held 12, then 7, and nothing 3 s after the last of them hung up. For
two Firefox participants it gives 12: two calls held 12 from start to end, one with the relay
forced and one without.

Sized at the high end, the 101 ports hold 25 relayed Chrome participants at once, each on one
network, or 16 on Firefox. ⚠️ Firefox users use up the range even on direct calls, so about
16 Firefox participants at once, in all calls together, is this file's real ceiling: a
meeting of 17 on Firefox fills it while nobody's media is relayed.

The sum counts calls and the check. Remote desktop, the overlay and tunnels use the same
relay, and what they hold was not measured here.

⚠️ A Firefox participant whose machine drops off the network holds its 6 relay ports for up
to an hour: measured, they came free 3600 s after they were allocated, 59 minutes after the
machine dropped. A Chrome one holds up to 4 for each network for up to 10 minutes. So the
range can be full after a meeting has ended, if its network went down under it.

### When the range is full

No participant is told. Only coturn's log says so, at this file's own log level:
`create_relay_ioa_sockets: no available ports`, one line for each allocation it refuses.
Measured with coturn narrowed to 6 ports in a lab copy of this file, the relay forced, and
three Chrome participants joining one after another: the range filled while the second
joined, coturn refused 6 allocations within half a second, and each connection that asked
after that got no relay at all.

| Participant | Sending | Receiving | What it had |
|---|---|---|---|
| first | relayed | no relay | its picture reached the second, and it saw nobody |
| second | relayed | relayed | it saw the first, and nobody could see it |
| third | no relay | no relay | nothing either way |

Which connections get the last ports follows the order their requests reach coturn. In two
earlier runs of the same call, with the browsers on the server's own machine, the range
filled as the third joined, and the second participant could receive but not send.

All three stayed in the call, every page with a tile for every participant, blank where no
media arrived, and no page showed an error. Nothing recovered: 2 ports came free 45 s in
and nobody took them, and when the first participant left and freed its last one, the other
two were as they had been 60 s later. A connection that gathered no relay never asks again,
and the app does not restart one: both transports only log the change
(`ui/src/stores/conference.ts:406` for sending, `:452` for receiving). Joining the call again
makes new connections, and they ask the relay again.

### What a vanished client leaves behind

Hanging up gives every port back within 3 s, and so does Firefox when its tab or the whole
browser is closed. Every other way out leaves ports held until their lifetime runs out: what
the client asked for, capped by coturn's `--max-allocate-lifetime` (3600 s by default, in
coturn 4.18.0's own `--help`; the file does not set it). A TCP allocation ends when its
connection does, so it outlives its client only when the client's machine is gone from the
network. Measured with the relay forced, in a four-party call once on Chrome and once on
Firefox, each participant leaving a different way, and in a three-party call of two Chrome
participants and one Firefox participant, where a Chrome one and the Firefox one closed the
call's tab and left the browser running. For a machine gone from the network, its network
was cut both ways and its browser killed behind the cut, so coturn never heard from it
again. The Firefox call was sampled for 66 minutes:

| How the participant left | Chrome 151 | Firefox 153 |
|---|---|---|
| hung up | all freed within 3 s | all freed within 3 s |
| closed the tab, the browser still running | TCP freed within 1 s, UDP held: 2 for each network | all freed within 3 s |
| closed the browser | TCP freed at once, UDP held: 2 for each network | all freed within 3 s |
| browser killed | TCP freed at once, UDP held: 2 for each network | TCP freed at once, its 3 UDP held |
| machine gone from the network | all held: up to 4 for each network | all 6 held |
| held for | 600 s after its last refresh, so 1 to 10 minutes: it asks for 600 s and refreshes every 540 s | 3600 s after its last refresh, so up to an hour: it asks for 3600 s |
| measured | every port left behind was freed 600 s after it was allocated | every port left behind was freed 3600 s after it was allocated, 59 minutes after the browser was killed or the machine dropped |

### Widening the range

Change `--min-port`, `--max-port` and the `49152-49252` line under `roomler`'s `ports:`
together, then run the check. To free the range now instead, end coturn: it starts again after
5 s with every allocation gone, including those of calls in progress, and the server runs on:

```bash
docker compose -f docker-compose.selfhost.yml --env-file .env.selfhost exec roomler sh -c 'kill $(pidof turnserver)'
```

The file keeps 101 on purpose: every port more costs every install memory and start time.
Docker sets up every published port each time the server starts, and unless its userland
proxy is off it runs two `docker-proxy` processes for each, one for IPv4 and one for IPv6.
Measured on a fresh install with 4 vCPUs and 4 GiB, Docker 29.1.3 and Compose 2.40.3, each
size started from `down`, with the whole machine's memory in use as `free` reports it:

| Relay ports | Docker's userland proxy | `docker-proxy` processes | Memory in use | `up -d` | Server restart to `/health` | Docker restart to `/health` |
|---|---|---|---|---|---|---|
| 101, this file | on, Docker's default | 336 | 1.2 GiB | 14 s | 9 s | 10 s |
| 501 | on | 1,136 | 2.3 GiB | 22 s | 33 s | 57 s |
| 1001 | on | 2,136 | 3.6 GiB, 192 MiB left | 37 s | 73 s | 106 s |
| 101 | off | 0 | 0.7 GiB | 13 s | 10 s | 11 s |
| 1001 | off | 0 | 0.7 GiB | 35 s | 90 s | 133 s |
| 3001 | off | 0 | 0.8 GiB | 163 s | 488 s | 687 s |

The 336 are two for each of the file's 168 published ports: the relay's 101, the SFU's 32
over UDP and 32 over TCP, 3478 over UDP and over TCP, and the HTTP port. With the proxy on,
each relay port costs two processes and about 2.8 MiB, so each 100 ports more cost about
280 MiB and hold about 25 more relayed Chrome participants on one network each, or 16 on
Firefox. The time grows faster than the range: a server restart took 9 s at 101 ports, 33 s
at 501, 73 to 90 s at 1001 and 8 minutes at 3001.

The userland proxy is a setting of the whole engine, for every container on the host:
`{ "userland-proxy": false }` in `/etc/docker/daemon.json`, then
`systemctl restart docker`. Docker then runs no process per port. That takes the memory
away, not the time: the restart time grows with the range either way.

⚠️ A server restart is also what a crash costs, and the relay is back only after it. So a wider
range makes every crash longer.

---

## Optional integrations

None of these are required to run the product; all are off until you supply
keys. Add them to the `roomler` service's `environment:` block, using the names
from [`.env.example`](../.env.example).

| Feature | Variables |
|---|---|
| Outbound email (invites, notifications, activation) | `ROOMLER__EMAIL__*` |
| OAuth sign-in (Google, GitHub, Microsoft, LinkedIn, Facebook) | `ROOMLER__OAUTH__*` |
| Web push | `ROOMLER__PUSH__*` |
| AI document recognition | `ROOMLER__CLAUDE__API_KEY` |
| Stripe billing | `ROOMLER__STRIPE__*` |

⚠️ `ROOMLER_AUTO_VERIFY=true` is the default **because no SMTP is configured out
of the box** — an account waiting on an activation email that can never arrive is
an account nobody can use. Set it to `false` once email works.

---

## Upgrading

```bash
git pull
docker compose -f docker-compose.selfhost.yml --env-file .env.selfhost pull
docker compose -f docker-compose.selfhost.yml --env-file .env.selfhost up -d
```

`git pull` is the step that moves the [pinned images](#what-is-pinned-and-what-that-costs-you);
`pull` alone fetches what the file you already have names. A source install replaces the last
two lines with `up -d --build`.

If your copy of the file names no `coturn_data` volume before that `git pull`, this `up -d` leaves two small
volumes behind. To remove them later, [note their names first](#volumes-an-older-install-left-behind).

Schema migrations run at startup and are leader-gated, so it is safe to restart
into a newer build. They only run forward, so take a [backup](#backups) before a
large jump.

An install from before #3383 has coturn in a container of its own. This `up -d` replaces it with the
one that lays coturn's files down and ends, so `coturn` reads `Exited (0)` from then on. Ports, the
secret and the addresses stay as they are, and there is nothing else to do.

### Volumes an older install left behind

Before #3405 the file named no volume for two paths its images declare: coturn's
`/var/lib/coturn` and mongo's `/data/configdb`. Docker kept each on an anonymous volume, and
an upgrade could leave one behind that not even `down -v` removes (#3405). The file names both
now. The first `up -d` on the new file leaves the old ones without a container, once, and no
later upgrade adds to them. They hold nothing you need: coturn's has only the `turndb` its
image ships, and mongo's is empty.

They are small, so leaving them there does no harm. To remove them, write down **this stack's**
two names before that first `up -d`, while its containers still hold them:

```bash
for s in mongo:/data/configdb coturn:/var/lib/coturn; do
  id=$(docker compose -f docker-compose.selfhost.yml --env-file .env.selfhost ps -aq "${s%%:*}")
  docker inspect "$id" --format "{{range .Mounts}}{{if eq .Destination \"${s#*:}\"}}{{.Name}}{{end}}{{end}}"
done | grep -E '^[0-9a-f]{64}$' | tee old-volumes.txt
```

It prints one long name for each. If it prints nothing, there is nothing to remove. After the
update, once the stack is up, read what the two hold:

```bash
while read -r v; do
  if docker volume inspect "$v" >/dev/null && out=$(docker run --rm -v "$v:/v:ro" busybox ls -A /v </dev/null); then
    echo "$v: $(printf '%s' "${out:-(empty)}" | tr '\n' ' ')"
  else
    echo "$v: NOT READ, leave it"
  fi
done < old-volumes.txt
```

Then `docker volume rm <name>` for a line that says `turndb` and nothing else, or `(empty)`.
`NOT READ` means that the read failed, and says nothing about what the volume holds.

⚠️ **Remove no volume whose name you did not note before the update.** Afterwards nothing tells
this stack's from another's: a second coturn stack that is stopped has an unused volume with only
`turndb` too. If the update has already run, leave the two where they are. And do not run
`docker volume prune`: it removes the unused anonymous volumes of every stack on the host, and
another project's may hold its data.

### Agent updates

⚠️ **Your server does not update your devices.** Each daemon looks for its updates on
`roomler.ai`, whichever server it is enrolled with, and installs the newest upstream
[release](https://github.com/roomler/roomler-ai/releases). Updating or rebuilding your
server image changes nothing on the devices.

**What a device asks, and where.** The first row is asked when the daemon starts and then
every 4 hours; on a Mac and on a per-user Linux install a helper asks every 6 hours instead.

| What | Host | In `agents/roomlerd/src/updater.rs` |
|---|---|---|
| the list of releases | `roomler.ai` | `DEFAULT_PROXY_URL`, `update_feed_url` |
| the same list, when that address gives no usable answer | `api.github.com` | `fetch_latest_release` |
| the package, and on Linux and macOS its signature file, at the address in the list | `github.com`, which sends the download on to `release-assets.githubusercontent.com` | `download_asset` |

So a device behind an allow-list needs, beside your own server, `roomler.ai`, `github.com`
and `release-assets.githubusercontent.com`; `api.github.com` only helps while `roomler.ai`
does not answer. On 2026-12-27 every address in the list was on `github.com`, and a request
for one was redirected to `release-assets.githubusercontent.com`. A device that cannot reach
them keeps the version it has and tries again later.

The desktop companion on Windows and Linux is found in the same list and downloaded from the
same hosts. What an *install* fetches, and from where, is in
[installation.md](installation.md#enrollment--what-every-path-does). The standalone tunnel
client is different: `roomler self-update` asks the server it is enrolled with for the list
and the program, and only the signature file comes from GitHub.

**To have the devices ask your server for the list**, set `ROOMLERD_UPDATE_URL` to
`https://<your-host>/api/agent/latest-release` in the environment of the process that
updates (there is no key for it in `config.toml`):

| Install | Where to set it | Then | Tried? |
|---|---|---|---|
| Windows | a variable of the whole machine, in an elevated PowerShell: `[Environment]::SetEnvironmentVariable('ROOMLERD_UPDATE_URL', '<address>', 'Machine')` | restart Windows | yes, on a machine-wide install whose daemon runs as SYSTEM: it updated from the list it was given. For the other installs only read in the code |
| Linux, system install | the line `ROOMLERD_UPDATE_URL=<address>` in `/etc/default/roomlerd` | `sudo systemctl restart roomlerd` | yes: the daemon asked the list it was given |
| Linux, per-user install | `sudo systemctl edit roomler-update.service`, with `[Service]` and `Environment=ROOMLERD_UPDATE_URL=<address>` | nothing: the helper reads it at its next run | no, only read in the code |
| macOS | the key `ROOMLERD_UPDATE_URL` under `EnvironmentVariables` in `/Library/LaunchDaemons/com.roomler.update.plist` | `sudo launchctl bootout system/com.roomler.update`, then `sudo launchctl bootstrap system` with that file. ⚠️ Every update writes the file anew, so after the first one the Mac asks `roomler.ai` again | no, only read in the code |

The tries used a stand-in list on the machine itself. No device has been read yet that takes its
list from a self-hosted server.

- **It replaces `roomler.ai` and nothing else.** Your server answers with a copy of GitHub's
  list, which it fetches from `api.github.com` itself and keeps for 15 minutes by default. The
  addresses in it are still GitHub's, so the devices still need both GitHub hosts, and the
  version they move to is still the upstream one.
- **The second address stays.** When your server gives no usable answer, the check asks
  `api.github.com`, as in the table above.
- **A build of your own does not install this way.** Whatever the list says, the daemon installs
  only a package that carries the publisher's signature: `G ROX LTD` on Windows, the release
  key built into the daemon elsewhere.
- On Windows, `roomlerd set-service-env-var` reaches the `Roomler` service and a daemon that
  runs as SYSTEM (tried too). A daemon the service starts as the signed-in person does not read
  this variable from there, so set it for the whole machine.

### What is pinned, and what that costs you

Every image in `docker-compose.selfhost.yml` names an exact version, so a fresh
install gets the bytes this file was tested with. A moving tag broke fresh installs
twice: `minio/minio` left Docker Hub (#2034), and a new `coturn/coturn:latest`
dropped a flag this file passed (#3287).

| Service | Image | Pinned by |
|---|---|---|
| `mongo` | `mongo:7.0.45` | digest |
| `redis` | `redis:7.4.12-alpine` | digest |
| `minio`, `minio-init` | `ghcr.io/gjovanov/minio:RELEASE.2026-09-22T19-25-18Z` | digest, on our own registry |
| `coturn` | `coturn/coturn:4.18.0-r0` | digest |
| `roomler` | `ghcr.io/roomler/roomler-ai:v0.4.273` | exact tag |

**The cost.** Upstream fixes, security fixes included, reach you only when this file
moves. Nothing updates on its own: `git pull` moves the pins, and `pull` then fetches
what they name. If you need a MongoDB or coturn fix before this file has it, move the
line yourself (below).

**A digest works on both architectures.** It names the multi-architecture index, so
amd64 and arm64 hosts resolve the same line to their own image.

**The Roomler image has a tag and no digest** because `up -d --build` cannot tag a
build with a digest: Compose stops with `failed to solve: build tag cannot contain a
digest`. The source build is the licence's promise, so it wins. The cost is that a tag
is only as fixed as our promise not to re-push it. `ROOMLER_IMAGE` in `.env.selfhost`
overrides the default, and accepts a digest if you never build from source. While it is
set, `git pull` no longer moves your server image: you move it.

**To move a pin yourself**, read the digest and edit the `image:` line:

```bash
docker pull mongo:7.0.46    # prints "Digest: sha256:…"
```

```yaml
image: mongo:7.0.46@sha256:…
```

A local edit to that line will conflict on your next `git pull` if we moved it too.

### How the Roomler tag moves

This part is for whoever maintains the repository; a self-hoster only runs `git pull`.

A release counts once the registry holds its image for **all five profiles**. The run of
`publish-selfhost-image.yml` that completes one opens a pull request from the branch
`ci/selfhost-image-bump`, or adds a commit to the open one. It changes two lines: the default in
`docker-compose.selfhost.yml` and the `roomler` row of the table above.

**What to do with the pull request.** Merge it when `Self-host pull` is green on its head, on
amd64 and arm64. The flow starts that run itself, because a pull request a workflow opens
starts no other workflow. The flow never merges. Close the pull request to skip a release:
the flow opens no second one for the same tag.

**No pull request?** If the publishing run warns that it was not opened, the repository does
not let a workflow open one. The change is ready on the branch, and the warning links the page
that opens it by hand. To have the next one opened for you, an administrator switches on
**Settings → Actions → General → Workflow permissions → "Allow GitHub Actions to create and
approve pull requests"**. If the checkbox is greyed out, the organisation's settings have to
allow it first. The publication is good either way.

**The check.** `Self-host pull` also compares the default with the registry every Monday, so a
tag is reported at most a week after it passes the limit. Its job `The Roomler tag follows the
releases` ends in one of three ways:

| Result | What it means | What to do |
|---|---|---|
| green | no newer complete release, or none older than 14 days | nothing; the log names any tag it ignored because a profile is missing |
| red, `The self-host tag is too old` | a newer complete release has been out for more than 14 days; the message names both tags and the age | merge the pull request above, or move the two lines by hand |
| red, `NOT CHECKED` | the registry gave no usable answer after three tries, so nothing is known about the tag | run the workflow again; if it repeats, check that the package is still public |

A tag that was skipped on purpose turns the check red too, until a newer one is merged. To ask
by hand, without a login: `node scripts/selfhost-tag.cjs check`.

## Backups

The state that matters lives in two volumes: `mongo_data` (everything except
files) and `minio_data` (uploaded files). The other three can be made again.

```bash
docker compose -f docker-compose.selfhost.yml --env-file .env.selfhost \
  exec -T mongo mongodump --archive --gzip \
  -u "$MONGO_ROOT_USERNAME" -p "$MONGO_ROOT_PASSWORD" --authenticationDatabase admin \
  > roomler-$(date +%F).archive.gz
```

Keep `.env.selfhost` with the backup. Losing `ROOMLER_JWT_SECRET` invalidates
every session and every enrolled agent's token — the fleet would have to
re-enroll.

---

## No plan limits

A self-hosted server holds no organization to a plan limit: no device or user
count, no cap on concurrent remote sessions, no meeting length. Plans are sold only
by the hosted service, through a module the self-hosted image is built without.
Every organization still shows `free` in the database, because nobody sold it
anything; on this server that name carries no limits (`Core::plans_sold`,
[FR-115](fr/FR-115-pricing-reshape.md)).

## Known limitations, stated plainly

- **Single node.** The compose stack is one API instance. Multi-pod scale-out is
  supported by the code (Redis fan-out, leader-gated startup) but is a
  Kubernetes topology, not this file — see
  [`multi-pod-scale-out.md`](multi-pod-scale-out.md).
- **No automatic TLS.** Deliberate: terminate it in whatever you already run.
- **coturn is optional and off the critical path.** The DERP floor over the
  API's own port already connects devices when no direct path exists. Only a
  browser [needs a direct path without it](#running-without-the-relay).
  That also means nothing fails loudly when it breaks: [check it](#how-to-tell-that-it-is-healthy).

## Getting help

[Open an issue](https://github.com/roomler/roomler-ai/issues). Include
`docker compose ... logs roomler | tail -100`, your OS, and whether you are
behind a reverse proxy — those three answer most of it.
